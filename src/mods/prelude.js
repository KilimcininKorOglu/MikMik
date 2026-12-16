// The function-hook engine's dispatcher, run in the engine's own realm of the
// mods worker (2.1.337 chunk 163 @324989045 `fR`/`wf`/`kf`, `Nl`/`ai` for
// `on`/`.catch`, chunk 154 @324721910 for the event table and the sites).
// Each hooks module runs in a realm of its own; what crosses between them is
// copied as plain data and frozen.
//
// Natives the worker installs before this runs: __log(level, text),
// __hookFailed(report), __hookNoted(toolUseId), __marksRead(markers), __core(dispatch, input) -> Promise,
// __sleep(ms) -> Promise, __now() -> ms, __op(plugin, op, args) -> answer,
// __opAsync(plugin, op, args) -> Promise of an answer (an operation that
// waits on the host: a fetch, a child process), __classicEvents (the
// settings hooks' event names).
(function (G) {
  "use strict";
  const log = (text, level) => G.__log(level === undefined ? "debug" : level, String(text));

  class HooksError extends Error {
    constructor(message) {
      super(message);
      this.name = "HooksError";
    }
  }

  // ---- The event table (`Te`, `M8t`, `gRs`) -------------------------------
  // The host's table (`mods::CALL_EVENTS`, `mods::HOOK_EVENTS`), which it
  // also checks a worker's sightings against.
  const CALLS = [...G.__callEvents];
  const EVENTS = [...G.__classicEvents.map((name) => `classic.${name}`), ...G.__hookEvents, ...CALLS];
  const STREAMING = ["turn.step", "process.spawn"];
  const NOUNS = new Set(EVENTS.filter((e) => e.includes(".")).map((e) => e.slice(0, e.indexOf("."))));
  const CORE_NOUNS = new Set(["plugin", "ui", "theme", "model", "audio", "mcp", "session", "turn", "prompt", "tool",
    "command", "config", "telemetry", "agent", "fs", "store", "state", "clock", "http", "process", "settings", "env",
    "vcs", "wasm"]);
  const EXACT_ONLY = ["process.open", "process.send"];
  // Boa runs without a JIT. HookBudget gives the hook and its recovery separate clocks.
  const BUDGET_MS = 40000;
  const CATCH_MS = 15000;
  const PROVIDER_MS = 10000;
  const REPEAT_MS = 10000; // Nt
  const MATCHER_TEXT = 65536; // $8t
  const TIER_CONTINUES = { prepend: ["user", "append", "builtin", "core"], user: [], append: ["core"], builtin: [], core: [] };

  // ---- Patterns (`Dt`, `b0`, `D8t`, `qSn`) ----------------------------------
  const LOOSE = /^[A-Za-z$_][\w$]*(?:\.[A-Za-z$_][\w$]*)*$/;
  let ID;
  try {
    ID = new RegExp("^[\\p{ID_Start}$_][\\p{ID_Continue}$]*$", "u");
  } catch {
    ID = /^[A-Za-z$_][\w$]*$/;
  }
  function parsePattern(pattern) {
    if (typeof pattern !== "string") return `${typeof pattern} is not an event name or a pattern (a string)`;
    const isNegated = pattern.startsWith("!");
    const body = isNegated ? pattern.slice(1) : pattern;
    if (isNegated && body === "*") return `"${pattern}" is not a pattern: it selects no event`;
    if (isNegated && body.startsWith("!")) return `"${pattern}" is not a pattern: "!" negates once`;
    const every = body === "*";
    const isPrefix = body.endsWith(".*");
    const name = isPrefix ? body.slice(0, -2) : body;
    if (!(every || LOOSE.test(name) || name.split(".").every((part) => ID.test(part))))
      return `"${pattern}" is not an event name or a pattern ("*", "<prefix>.*", or "!" before either)`;
    return {
      isNegated,
      selection: every ? { kind: "every" } : isPrefix ? { kind: "prefix", prefix: name } : { kind: "name", name },
    };
  }
  const isGlob = (pattern) => pattern === "*" || pattern.endsWith(".*") || pattern.startsWith("!");
  function selects(pattern, event) {
    const parsed = parsePattern(pattern);
    if (typeof parsed === "string") return false;
    const { selection } = parsed;
    const hit = selection.kind === "every" ? true
      : selection.kind === "prefix" ? event.startsWith(`${selection.prefix}.`)
        : event === selection.name;
    return parsed.isNegated ? !hit : hit;
  }
  const isTelemetry = (name) => name.startsWith("telemetry.");
  const hears = (pattern, event, isOrganizations) =>
    selects(pattern, event) &&
    (event !== "tool.run" || pattern === event) &&
    (pattern === event || !EXACT_ONLY.includes(event)) &&
    (event !== "ui.key" || pattern === event || isOrganizations) &&
    (!isTelemetry(event) || isTelemetry(pattern));
  // `ZX` (@324775975): `<noun>.<verb>`, each an identifier with no
  // default-ignorable character (`vNi`), its noun not the core's.
  const OWN_PART = "(?!\\p{Default_Ignorable_Code_Point})[\\p{ID_Start}$_](?:(?!\\p{Default_Ignorable_Code_Point})[\\p{ID_Continue}$])*";
  const OWN_EVENT = new RegExp(`^${OWN_PART}\\.${OWN_PART}$`, "u");
  const isCustomEvent = (name) => OWN_EVENT.test(name) && !CORE_NOUNS.has(name.slice(0, name.indexOf("."))) && !EVENTS.includes(name);

  // ---- Values (`Zn`, `bq`, matchers `Tit`/`Xt`) ----------------------------
  const tag = (value) => Object.prototype.toString.call(value);
  const isRegExp = (value) => tag(value) === "[object RegExp]";
  const isErrorValue = (value) => tag(value) === "[object Error]";
  function isPlain(value) {
    if (typeof value !== "object" || value === null || Array.isArray(value) || isRegExp(value)) return false;
    const proto = Object.getPrototypeOf(value);
    return proto === null || Object.getPrototypeOf(proto) === null;
  }
  function describe(value) {
    if (value === undefined) return "undefined";
    if (typeof value === "function") return "a function";
    if (typeof value === "object" && value) {
      const name = tag(value).replace(/^\[object |\]$/g, "");
      return name === "Object" ? "an object" : `a ${name}`;
    }
    return `a ${typeof value}`;
  }
  function checkMatcherValue(value, where, path) {
    const at = path === "" ? "" : ` at ${path}`;
    if (isRegExp(value)) {
      const flags = value.flags;
      const sticky = flags.includes("g") ? "g" : flags.includes("y") ? "y" : undefined;
      if (sticky) throw new HooksError(`${where}: matcher${at} is a RegExp with the ${sticky} flag, which keeps state between tests; drop it`);
      if (/\([^()]*[+*?}]\)\s*[+*{]/.test(value.source))
        throw new HooksError(`${where}: matcher${at} is a RegExp with a nested quantifier (${value.source}), which can backtrack without bound; rewrite it`);
      return;
    }
    if (Array.isArray(value)) {
      value.forEach((item, index) => checkMatcherValue(item, where, `${path}[${index}]`));
      return;
    }
    if (isPlain(value)) {
      if (Object.hasOwn(value, "$$regex"))
        throw new HooksError(`${where}: matcher${at} uses the reserved key $$regex (how a RegExp crosses the worker boundary); a RegExp goes in as a RegExp`);
      if (Object.hasOwn(value, "__proto__")) throw new HooksError(`${where}: matcher${at} has the key __proto__, which a matcher does not keep`);
      for (const [key, item] of Object.entries(value)) checkMatcherValue(item, where, path === "" ? key : `${path}.${key}`);
      return;
    }
    switch (typeof value) {
      case "string":
        if (value.length > MATCHER_TEXT)
          throw new HooksError(`${where}: matcher${at} is a string longer than ${MATCHER_TEXT} characters, which cannot match`);
        return;
      case "number":
      case "boolean":
        return;
      case "object":
        if (!value) return;
    }
    throw new HooksError(`${where}: matcher${at} must be a string, a number, a boolean, null, a RegExp, an array of those, or a nested object; got ${describe(value)}`);
  }
  function copyMatcher(value) {
    if (isRegExp(value)) return new RegExp(value.source, value.flags);
    if (Array.isArray(value)) return value.map(copyMatcher);
    if (isPlain(value)) {
      const out = {};
      for (const key of Object.keys(value)) out[key] = copyMatcher(value[key]);
      return out;
    }
    return value;
  }
  function someLeaf(items, test) {
    const seen = new Set([items]);
    const stack = [{ items, next: 0 }];
    while (stack.length > 0) {
      const top = stack[stack.length - 1];
      if (top.next >= top.items.length) {
        stack.pop();
        continue;
      }
      const index = top.next++;
      if (!(index in top.items)) continue;
      const item = top.items[index];
      if (!Array.isArray(item)) {
        if (test(item)) return true;
      } else if (!seen.has(item)) {
        seen.add(item);
        stack.push({ items: item, next: 0 });
      }
    }
    return false;
  }
  const asText = (value) => (typeof value === "object" && value !== null && typeof value.toString !== "function" ? "[object Object]" : String(value));
  function matches(matcher, value) {
    if (Array.isArray(matcher)) return matcher.some((item) => matches(item, value));
    if (Array.isArray(value)) return someLeaf(value, (item) => matches(matcher, item));
    if (typeof matcher !== "object" || matcher === null) return matcher === value;
    if (isPlain(matcher)) {
      if (typeof value !== "object" || !value) return false;
      for (const key of Object.keys(matcher)) {
        if (Object.hasOwn(value, key) ? !matches(matcher[key], value[key]) : !(Array.isArray(matcher[key]) && matcher[key].includes(undefined)))
          return false;
      }
      return true;
    }
    if (!isRegExp(matcher)) return false;
    const text = asText(value);
    if (text.length > MATCHER_TEXT) {
      log(`matcher: a value of ${text.length} characters is past the ${MATCHER_TEXT} a RegExp matcher reads; it matches, so the hook decides`);
      return true;
    }
    return RegExp.prototype.exec.call(matcher, text) !== null;
  }

  // Plain data, copied into this realm and frozen: what one plugin hands
  // another (`e`, `next(e)`'s argument, a result). Functions ride along.
  // The copy walks without recursing (`make`, 2.1.337 @323217414): a value
  // seen twice is copied once, `__proto__` keys are left out, and a value
  // nesting deeper than `_wr` levels is refused (`o7t`, @323190778), an error
  // that fails closed (`kSr`'s `vHs`, @325131706).
  const NESTING = 28000;
  const failsClosed = new WeakSet();
  function copy(value) {
    if (typeof value !== "object" || value === null || isRegExp(value)) return value;
    const seen = new WeakMap();
    const made = [];
    const make = (item, depth) => {
      if (depth > NESTING) {
        const deep = new HooksError(`nesting deeper than ${NESTING} levels is not supported`);
        failsClosed.add(deep);
        throw deep;
      }
      const out = Array.isArray(item) ? [] : {};
      seen.set(item, out);
      made.push(out);
      return out;
    };
    const keysOf = (item) => (Array.isArray(item) ? null : Object.keys(item));
    const root = make(value, 1);
    const stack = [{ src: value, out: root, keys: keysOf(value), at: 0, depth: 1 }];
    while (stack.length > 0) {
      const frame = stack[stack.length - 1];
      const length = frame.keys === null ? frame.src.length : frame.keys.length;
      if (frame.at >= length) {
        stack.pop();
        continue;
      }
      const key = frame.keys === null ? frame.at : frame.keys[frame.at];
      frame.at += 1;
      if (key === "__proto__") continue;
      const item = frame.src[key];
      if (typeof item !== "object" || item === null || isRegExp(item)) {
        frame.out[key] = item;
        continue;
      }
      const hit = seen.get(item);
      if (hit !== undefined) {
        frame.out[key] = hit;
        continue;
      }
      const child = make(item, frame.depth + 1);
      frame.out[key] = child;
      stack.push({ src: item, out: child, keys: keysOf(item), at: 0, depth: frame.depth + 1 });
    }
    for (const out of made) Object.freeze(out);
    return root;
  }
  const plain = (value) => copy(value);
  function same(a, b) {
    if (a === b) return true;
    if (typeof a !== "object" || typeof b !== "object" || a === null || b === null) return false;
    if (Array.isArray(a) !== Array.isArray(b)) return false;
    const ka = Object.keys(a);
    const kb = Object.keys(b);
    return ka.length === kb.length && ka.every((key) => Object.hasOwn(b, key) && same(a[key], b[key]));
  }

  // ---- Error text (`pe`, `Pr`, `iee`, `Gt`, `pSr`) --------------------------
  const textOf = (error) => {
    try {
      return String(isErrorValue(error) ? error.message : error);
    } catch {
      return "a value with no text";
    }
  };
  const NAME = /^[A-Z][a-zA-Z]{0,63}$/;
  function kindOf(error) {
    try {
      if (!isErrorValue(error)) return "unknown";
      const name = error instanceof HooksError && error.thrownName !== undefined ? error.thrownName : error.name;
      return typeof name === "string" && NAME.test(name) ? name : "Error";
    } catch {
      return "unknown";
    }
  }
  const errorFacts = (error) => `errorKind=${kindOf(error)} errorChars=${textOf(error).length}`;
  function firstLine(text) {
    const line = (text.split(/\r?\n/u)[0] ?? "").replace(/^\s+/u, "").trimEnd();
    return line.length <= 120 ? line : line.slice(0, 117) + "...";
  }
  function thrownText(error) {
    let prefix = "";
    try {
      const name = error instanceof HooksError ? error.thrownName : isErrorValue(error) ? error.name : undefined;
      if (name !== undefined) prefix = `${name}: `;
    } catch {}
    return firstLine(`${prefix}${textOf(error)}`);
  }
  const seconds = (ms) => (ms >= 1000 && ms % 1000 === 0 ? `${ms / 1000}s` : `${ms}ms`);

  // ---- The sites: what an event's argument and result may be ----------------
  const isObject = (value) => typeof value === "object" && value !== null && !Array.isArray(value);
  function pinnedChange(keys, passed, received) {
    const changed = keys.find((key) => !same(passed[key], received[key]));
    return changed === undefined ? undefined : `a changed ${changed} (the envelope is the engine's; a rewrite keeps ${keys.join(", ")})`;
  }
  function restore(keys, passed, received) {
    const missing = keys.filter((key) => !Object.hasOwn(passed, key) && Object.hasOwn(received, key));
    if (missing.length === 0) return passed;
    const out = { ...passed };
    for (const key of missing) out[key] = received[key];
    return out;
  }
  const isTextList = (value) => Array.isArray(value) && value.every((item) => typeof item === "string");
  function promptContextProblem({ blocks, instructionFiles }) {
    if (!Array.isArray(blocks)) return "no { blocks } (a list of { name, text })";
    const names = new Set();
    for (const [index, block] of blocks.entries()) {
      if (!isObject(block)) return `a block that is not { name, text } (at ${index})`;
      if (typeof block.name !== "string" || !block.name) return `a block without a name (at ${index})`;
      if (typeof block.text !== "string") return `a block whose text is not a string (${block.name})`;
      if (names.has(block.name)) return `two blocks named ${block.name} (the engine keys the context by name)`;
      names.add(block.name);
    }
    if (instructionFiles === undefined) return;
    if (!Array.isArray(instructionFiles)) return "instructionFiles that is not a list of { path, kind, content }";
    const paths = new Set();
    const kinds = ["managed", "user", "project", "local", "memory"];
    for (const [index, file] of instructionFiles.entries()) {
      if (!isObject(file)) return `an instruction file that is not { path, kind, content } (at ${index})`;
      if (typeof file.path !== "string" || !file.path) return `an instruction file without a path (at ${index})`;
      if (!kinds.includes(file.kind)) return `an instruction file whose kind is not one of ${kinds.join(", ")}`;
      if (typeof file.content !== "string") return `an instruction file whose content is not a string (${file.path})`;
      if (file.parent !== undefined && typeof file.parent !== "string") return `an instruction file whose parent is not a string (${file.path})`;
      if (paths.has(file.path)) return `two instruction files with the path ${file.path}`;
      paths.add(file.path);
    }
  }
  function contextProblem(context) {
    if (context !== undefined && !isTextList(context)) return "a context that is not a list of texts";
    return (context ?? []).some((item) => item === "") ? "a context with an empty entry" : undefined;
  }
  function contextKept(context, below) {
    const own = context ?? [];
    return below.every((entries) => (entries ?? []).every((entry) => own.includes(entry)))
      ? undefined
      : "a context without an entry a hook below attached (a hook adds to the context its next gave it; it may not leave an entry out)";
  }
  const afterNext = (key, result, below) =>
    result[key] !== undefined && below.some((made) => made[key] === undefined)
      ? `a ${key} after its next() was answered (${key} in place of next)`
      : undefined;
  const resultObject = (check) => (result, e, below) => (isObject(result) ? check(result, e, below) : "something that is not a result object");
  const TOOL_PINNED = ["tool", "tool_use_id", "agentId", "consent", "$shadowed"];
  // `nr`: a tool check's verdicts.
  const DECISIONS = ["allow", "ask", "deny"];
  // `dn`, `s_l`: what a diff asks, the states a change is in.
  const VCS_DIFF_KEYS = ["path", "vcs", "base", "paths", "isStatOnly"];
  const CHANGE_STATES = ["modified", "added", "deleted", "untracked", "conflict"];
  // `uf`, `mf`, `cHs`, `Lqn`, `Fo`, `jM`
  let LINE;
  try {
    LINE = new RegExp("^[^\\p{Cc}\\p{Zl}\\p{Zp}]+$", "u");
  } catch {
    LINE = /^[^\u0000-\u001f\u007f-\u009f\u2028\u2029]+$/;
  }
  const isLine = (value) => typeof value === "string" && value.length <= 4096 && LINE.test(value);
  const isAbsolute = (value) => typeof value === "string" && /^(?:\/|[A-Za-z]:[\\/]|\\\\)/u.test(value) && !value.includes("\u0000");
  const isSlug = (value) => typeof value === "string" && /^[a-z][a-z0-9-]{0,31}$/u.test(value);
  const isLabel = (value) => typeof value === "string" && value !== "" && value.length <= 4096;
  const isCount = (value) => typeof value === "number" && Number.isInteger(value) && value >= 0;
  const holds = (root, path) => root === path || path.startsWith(root.endsWith("/") ? root : `${root}/`);
  // `df`: a working copy `vcs.detect` answers for `e.path`.
  function workingCopyProblem(result, e, below) {
    const { vcs, root, mainRoot, branch } = result;
    if (below.some((made) => made !== null && Object.entries(made).every(([key, value]) => result[key] === value))) return undefined;
    if (!isSlug(vcs)) return "no { vcs } (a short lowercase slug)";
    if (!(isLine(root) && isAbsolute(root) && (below.some((made) => made?.root === root) || holds(root, e.path))))
      return "no { root } (absolute, and `path` or a folder above it)";
    if (mainRoot !== null && !(isLine(mainRoot) && isAbsolute(mainRoot))) return "no { mainRoot } (an absolute path, or null)";
    if (branch !== null && typeof branch !== "string") return "no { branch } (text, or null)";
    const bad = ["revision", "defaultBranch", "remote"].find((key) => result[key] !== null && !isLine(result[key]));
    return bad && `no { ${bad} } (one line of text, or null)`;
  }
  // `Mo`: one copy `vcs.list` or `vcs.isolate` answers.
  function listedCopyProblem(copy, below) {
    const { path, vcs, branch, revision } = copy;
    if (!isAbsolute(path)) return "a path that is not absolute";
    if (!isSlug(vcs)) return "a vcs that is not a short lowercase slug";
    if ([branch, revision].some((value) => value !== undefined && typeof value !== "string")) return "a branch or a revision that is not a string";
    return below.some((made) => made.deny === undefined && made.path !== path) ? "a path other than the one its next() answered (answer in place of next)" : undefined;
  }
  // `af`
  function statusProblem({ changes, unpublished, revision }) {
    if (!(Array.isArray(changes) && changes.every((change) => isObject(change) && typeof change.path === "string" && CHANGE_STATES.includes(change.state))))
      return `changes that are not a list of { path, state } (${CHANGE_STATES.join(", ")})`;
    if (!(typeof unpublished === "number" && Number.isSafeInteger(unpublished) && unpublished >= 0)) return "an unpublished that is not a whole number, 0 or more";
    return revision === undefined || typeof revision === "string" ? undefined : "a revision that is not a string";
  }
  // ---- Render trees (`_1e` @324769098, `pze` @324836939, `tHs` @324853430) --
  // The elements each surface draws (`_1e`), and whether each is a block or
  // runs inline (`ZSn`).
  const SURFACE_ELEMENTS = {
    terminal: ["Box", "Text", "Button", "Input", "Select", "Link", "Code", "Markdown", "Progress", "Client", "Raster", "Image"],
    desktop: ["Box", "Text", "Button", "Input", "Select", "Svg", "Link", "Code", "Markdown", "Progress", "Client", "Shader", "Image"],
    mobile: ["Box", "Text", "Button", "Input", "Select", "Svg", "Link", "Code", "Markdown", "Progress", "Shader", "Image"],
    vscode: ["Box", "Text", "Button", "Input", "Select", "Svg", "Link", "Code", "Markdown", "Progress", "Image"],
  };
  const ELEMENT_KIND = {
    Box: "block", Button: "block", Input: "block", Select: "block", Svg: "block", Code: "block", Markdown: "block",
    Progress: "block", Client: "block", Raster: "block", Image: "block", Text: "inline", Link: "inline",
  };
  // `m_l`/`$Ee`: an element as a constructor hands it out is frozen whole.
  function deepFreeze(value, seen = new Set()) {
    if (typeof value !== "object" || value === null || seen.has(value)) return value;
    seen.add(value);
    if (Array.isArray(value) || isPlain(value)) {
      for (const item of Array.isArray(value) ? value : Object.values(value)) deepFreeze(item, seen);
      Object.freeze(value);
    }
    return value;
  }
  // `Qo`, `Nn`: a tag of `$.ui.resolve(e)`'s table builds through `h`.
  function construct(type, props) {
    const { children, ...rest } = props ?? {};
    const list = children === undefined ? [] : Array.isArray(children) ? children : [children];
    const made = G.__jsx.h(type, rest, ...list);
    if (typeof made !== "object" || !made) throw new TypeError("the element constructor did not build an element");
    return made;
  }
  // `Dn`: a Shader keeps what it was given, its children flat.
  const shader = ({ children, ...rest }) => deepFreeze({
    type: "Shader",
    props: Object.fromEntries(Object.entries(rest).filter(([, value]) => value !== undefined)),
    children: [children ?? []].flat(),
  });
  // `n_l`: one frozen table per surface.
  const tables = new Map();
  function elementTable(surface) {
    let table = tables.get(surface);
    if (table === undefined) {
      table = Object.create(null);
      for (const name of SURFACE_ELEMENTS[surface]) table[name] = name === "Shader" ? shader : (props) => deepFreeze(construct(name, props));
      Object.freeze(table);
      tables.set(surface, table);
    }
    return table;
  }
  // `Wgl`, `$gl`, `Dgl`, `Bgl`, `PRs`/`LRs`, `FSr`, `h0t`, `Ngl`, `WNi`.
  const SPACE_KEYS = new Set(["columnGap", "rowGap", "marginX", "marginY", "marginLeft", "marginRight", "marginTop", "marginBottom",
    "paddingX", "paddingY", "paddingLeft", "paddingRight", "paddingTop", "paddingBottom", "gap", "margin", "padding"]);
  const SPACE_WORDS = ["xs", "sm", "md", "lg", "xl"];
  const PROPS_OF = {
    Box: new Set(["flexDirection", "flexGrow", "flexShrink", "flexWrap", "alignItems", "alignSelf", "justifyContent", "gap", "columnGap",
      "rowGap", "width", "height", "minWidth", "minHeight", "margin", "marginX", "marginY", "marginTop", "marginBottom", "marginLeft",
      "marginRight", "padding", "paddingX", "paddingY", "paddingTop", "paddingBottom", "paddingLeft", "paddingRight", "borderStyle",
      "borderColor", "borderDimColor", "backgroundColor", "overflow", "overflowX", "overflowY", "display", "blur", "mono", "position",
      "top", "left", "right", "bottom", "anchor"]),
    Text: new Set(["color", "backgroundColor", "dimColor", "size", "weight", "mono", "tabular", "bold", "italic", "underline",
      "strikethrough", "inverse", "dir", "wrap", "maxLines"]),
  };
  const COMMAND_ROW_TEXT = new Set(["color", "backgroundColor", "dimColor", "weight", "bold", "italic", "underline", "strikethrough", "inverse"]);
  const ASK_BOX = new Set(["flexDirection", "flexShrink", "alignItems", "alignSelf", "justifyContent", "borderStyle", "borderColor",
    "borderDimColor", "backgroundColor", ...SPACE_KEYS]);
  const SIZE_KEYS = new Set(["width", "height", "minWidth", "minHeight"]);
  const EDGE_KEYS = new Set(["top", "left", "right", "bottom"]);
  const COLOR_KEYS = new Set(["color", "backgroundColor", "borderColor"]);
  const FLAG_KEYS = new Set(["dimColor", "bold", "italic", "underline", "strikethrough", "inverse", "borderDimColor", "mono", "tabular"]);
  const CONCEALING = new Set(["blur", "display", "mono", "overflow", "overflowX", "overflowY", "position", ...SIZE_KEYS, ...EDGE_KEYS]);
  const CELLS = 10000; // `S1e`
  const NODES = 20000; // `Vfe`
  const VALUES = {
    flexDirection: ["row", "column", "row-reverse", "column-reverse"],
    flexWrap: ["nowrap", "wrap", "wrap-reverse"],
    alignItems: ["flex-start", "center", "flex-end", "stretch"],
    alignSelf: ["flex-start", "center", "flex-end", "auto"],
    justifyContent: ["flex-start", "center", "flex-end", "space-between", "space-around", "space-evenly"],
    overflow: ["visible", "hidden"],
    overflowX: ["visible", "scroll"],
    overflowY: ["scroll"],
    display: ["flex", "none"],
    position: ["relative", "absolute"],
    anchor: ["above"],
    dir: ["ltr", "rtl"],
    wrap: ["wrap", "end", "middle", "truncate-end", "truncate", "truncate-middle", "truncate-start", "clip"],
    borderStyle: ["single", "double", "round", "bold", "singleDouble", "doubleSingle", "classic", "arrow"],
    size: ["caption", "footnote", "body", "heading", "title"],
    weight: ["regular", "medium", "semibold", "bold"],
  };
  // `pxo`: what a prop's value may be.
  function valueProblem(name, value) {
    const allowed = VALUES[name];
    if (allowed !== undefined) return typeof value === "string" && allowed.includes(value) ? undefined : `must be one of ${allowed.join(", ")}`;
    if (SIZE_KEYS.has(name)) {
      if (typeof value === "number") return Number.isFinite(value) && value >= 0 && value <= CELLS ? undefined : `must be a finite number between 0 and ${CELLS}`;
      return typeof value === "string" && /^\d{1,3}%$/.test(value) ? undefined : "must be a number or a percentage";
    }
    if (name === "flexGrow" || name === "flexShrink" || SPACE_KEYS.has(name)) {
      if (typeof value === "number" && Number.isFinite(value) && Math.abs(value) <= CELLS) return undefined;
      if (SPACE_KEYS.has(name) && SPACE_WORDS.includes(value)) return undefined;
      return SPACE_KEYS.has(name) ? `must be a number of cells from -${CELLS} to ${CELLS}, or one of ${SPACE_WORDS.join(", ")}` : `must be a finite number within ${CELLS}`;
    }
    if (EDGE_KEYS.has(name)) return typeof value === "number" && Math.abs(value) <= CELLS ? undefined : `must be a finite number within ${CELLS} (character cells)`;
    if (name === "maxLines") return typeof value === "number" && Number.isInteger(value) && value >= 1 && value <= CELLS ? undefined : `must be a whole number from 1 to ${CELLS}`;
    if (name === "blur") return typeof value === "number" && value >= 0 && value <= 4 ? undefined : "must be a finite number from 0 to 4 (character cells)";
    if (COLOR_KEYS.has(name)) return typeof value === "string" && /^[#a-zA-Z0-9_().,% -]{1,40}$/.test(value) ? undefined : "must be a color (a theme key, a name, or hex)";
    if (FLAG_KEYS.has(name)) return typeof value === "boolean" ? undefined : "must be a boolean";
    return "has no value rule";
  }
  // `RSr`, `up`, `Ewt`, `vxo` (@324777781, @324885370, @324886179): the
  // ways a fill writes the box, its decorations and its caret.
  const FILL_MODES = ["replace", "append", "insert"];
  const DECORATION_STYLE = ["color", "backgroundColor", "dimColor", "bold", "italic", "underline", "strikethrough"];
  const DECORATION_KEYS = ["start", "end", ...DECORATION_STYLE, "virtualText"];
  const styleValue = (value) => (typeof value === "string" || typeof value === "number" || typeof value === "boolean" ? value : "");
  function decorationProblem(run) {
    if (!isObject(run)) return " must be an object with start and end";
    const stray = Object.keys(run).find((key) => !DECORATION_KEYS.includes(key));
    if (stray !== undefined) return `.${stray} is not a decoration key (${DECORATION_KEYS.join(", ")})`;
    const offset = ["start", "end"].find((key) => !Number.isInteger(run[key]));
    if (offset !== undefined) return `.${offset} must be an integer (a UTF-16 offset)`;
    if (!(run.virtualText === undefined || typeof run.virtualText === "string")) return ".virtualText must be a string";
    for (const key of DECORATION_STYLE) {
      const wrong = run[key] === undefined ? undefined : valueProblem(key, styleValue(run[key]));
      if (wrong !== undefined) return `.${key} ${wrong}`;
    }
    return undefined;
  }
  function decorationsProblem(decorations) {
    if (decorations === undefined) return undefined;
    if (!Array.isArray(decorations)) return "decorations must be an array of { start, end } runs";
    for (let index = 0; index < decorations.length; index += 1) {
      const problem = decorationProblem(decorations[index]);
      if (problem !== undefined) return `decorations[${index}]${problem}`;
    }
    return undefined;
  }
  const cursorProblem = (cursor) => (cursor === undefined || Number.isInteger(cursor) ? undefined : "cursor must be an integer");
  // `G8t`/`KM`: escapes and lone surrogate halves.
  const CONTROL = /[\u0000-\u0008\u000b-\u001f\u007f-\u009f]|[\ud800-\udbff](?![\udc00-\udfff])|(?:[^\ud800-\udbff]|^)[\udc00-\udfff]/;
  const isNonBlank = (value) => typeof value === "string" && value.trim() !== "";
  // `cFi`: the leaf elements' own rules (`$Ni`, `rFi`, `zNi`, `oFi`, `GSr`).
  const LEAF_RULES = {
    Button(node) {
      const { props } = node;
      const keys = ["key", "label", "hotkey", "action", "plain", "dimColor", "variant", "role", "autoFocus"];
      if (!(isObject(props) && isNonEmptyString(props.key) && typeof props.label === "string" && Object.keys(props).every((key) => keys.includes(key))))
        return 'Button props must be { key, label }, both strings, hotkey a digit, a letter or punctuation, action a keybinding action, dimColor a boolean, variant "primary" or "secondary", role "dismiss" and autoFocus true';
      const { key, plain, dimColor, variant, role, autoFocus, hotkey } = props;
      if (plain !== undefined && plain !== true) return `Button "${key}" plain is true or absent`;
      if (dimColor !== undefined && typeof dimColor !== "boolean") return `Button "${key}" dimColor is a boolean or absent`;
      if (variant !== undefined && variant !== "primary" && variant !== "secondary") return `Button "${key}" variant is "primary", "secondary" or absent`;
      if (role !== undefined && role !== "dismiss") return `Button "${key}" role is "dismiss" or absent`;
      if (autoFocus !== undefined && autoFocus !== true) return `Button "${key}" autoFocus is true or absent`;
      if (hotkey !== undefined && (typeof hotkey !== "string" || !/^[!-@[-~]$/.test(hotkey)))
        return `Button "${key}" hotkey must be one digit 0-9, one lowercase letter a-z or one ASCII punctuation mark (/ ? . [ -)`;
      return undefined;
    },
    Progress(node) {
      const { props, children } = node;
      if (!isObject(props)) return "Progress props must be { label } and any of value, max, valueText, color";
      if (children !== undefined) return "Progress takes no children";
      const { label, value, max, valueText, color, ...rest } = props;
      const [extra] = Object.keys(rest);
      if (extra !== undefined) return `Progress prop "${extra}" is not allowed`;
      if (!isNonBlank(label)) return "Progress label must be a non-blank string";
      if ((value !== undefined && typeof value !== "number") || (max !== undefined && typeof max !== "number")) return "Progress value and max must be numbers";
      if (valueText !== undefined && typeof valueText !== "string") return "Progress valueText must be a string";
      const wrong = color === undefined ? undefined : typeof color === "string" ? valueProblem("color", color) : "must be a color (a theme key, a name, or hex)";
      return wrong === undefined ? undefined : `Progress prop "color" ${wrong}`;
    },
    Code(node) {
      const { props, children } = node;
      if (!isObject(props)) return "Code props must be { source }";
      if (children !== undefined) return "Code takes no children";
      const { source, language, path, startLine, format, wrap, ...rest } = props;
      const [extra] = Object.keys(rest);
      if (extra !== undefined) return `Code prop "${extra}" is not allowed`;
      if (typeof source !== "string") return "Code source must be a string";
      if (!(startLine === undefined || (typeof startLine === "number" && Number.isSafeInteger(startLine) && startLine >= 1))) return "Code startLine must be a positive integer";
      if (format !== undefined && format !== "source" && format !== "diff") return 'Code format is "source" or "diff"';
      return wrap === undefined || wrap === "wrap" || wrap === "truncate-end" ? undefined : 'Code wrap is "wrap" or "truncate-end"';
    },
    Markdown(node) {
      const { props, children } = node;
      const keys = ["key", "text", "dimColor", "pressableLinks"];
      if (!(isObject(props) && Object.keys(props).every((key) => keys.includes(key))))
        return "Markdown props must be { text }, a string, key a string, dimColor a boolean and pressableLinks a list of hrefs";
      if (children !== undefined) return "Markdown takes no children";
      if (typeof props.text !== "string") return "Markdown text must be a string";
      const named = props.key === undefined ? "Markdown" : `Markdown "${props.key}"`;
      if (props.dimColor !== undefined && typeof props.dimColor !== "boolean") return `${named} dimColor is a boolean or absent`;
      return node.press === undefined && props.pressableLinks !== undefined ? `${named} names pressableLinks but answers no press (onLinkPress)` : undefined;
    },
    // `ZNi` (2.1.337 @324817395): an Input is { key } and any of its texts,
    // rows and autoFocus.
    Input(node) {
      const { props } = node;
      if (!(isObject(props) && Object.keys(props).every((key) => key === "key" || key === "rows" || key === "autoFocus" || INPUT_TEXTS.includes(key)) && isNonEmptyString(props.key)))
        return "Input props must be { key } and any of label, placeholder, value, submitLabel, rows, autoFocus";
      const { key, rows } = props;
      const problem = INPUT_TEXTS.map((name) => textProblem(name, props[name])).find((wrong) => wrong !== undefined)
        ?? (rows === undefined || (Number.isSafeInteger(rows) && rows >= 1) ? undefined : "rows must be a whole number, 1 or more")
        ?? autoFocusProblem(props.autoFocus);
      if (problem !== undefined) return `Input "${key}" ${problem}`;
      return node.children === undefined ? undefined : `Input "${key}" takes no children`;
    },
    // `lFi` (@324823745): a Select is { key, options } and any of label,
    // value and autoFocus; its options' values are unique.
    Select(node) {
      const { props } = node;
      if (!(isObject(props) && isNonEmptyString(props.key) && Object.keys(props).every((key) => ["key", "label", "options", "value", "autoFocus"].includes(key))))
        return "Select props must be { key, options } and any of label, value, autoFocus";
      const { key, options } = props;
      const listed = Array.isArray(options) && options.length > 0 && options.length <= SELECT_OPTIONS;
      const seen = new Set();
      const problem = textProblem("label", props.label) ?? longTextProblem("value", props.value)
        ?? (listed ? options.map((option) => optionProblem(option, seen)).find((wrong) => wrong !== undefined) : `options must be 1 to ${SELECT_OPTIONS} entries`)
        ?? autoFocusProblem(props.autoFocus)
        ?? (node.children === undefined ? undefined : "takes no children");
      return problem === undefined ? undefined : `Select "${key}" ${problem}`;
    },
  };
  // `$Rs`, `jRs`: an Input's texts; the most options a Select lists.
  const INPUT_TEXTS = ["label", "placeholder", "value", "submitLabel"];
  const SELECT_OPTIONS = 64;
  // `NEe`: a text that is a string without control characters.
  function textProblem(name, value) {
    if (value !== undefined && typeof value !== "string") return `${name} must be a string`;
    return typeof value === "string" && CONTROL.test(value) ? `${name} holds a control character` : undefined;
  }
  // `Hit`: the same, at most `CELLS` characters long.
  function longTextProblem(name, value) {
    if (value !== undefined && typeof value !== "string") return `${name} must be a string`;
    if (typeof value === "string" && value.length > CELLS) return `${name} longer than ${CELLS} characters`;
    return typeof value === "string" && CONTROL.test(value) ? `${name} holds a control character` : undefined;
  }
  // `W8t`.
  const autoFocusProblem = (value) => (value === undefined || value === true ? undefined : "autoFocus is true or absent");
  // `aFi`: one option of a Select.
  function optionProblem(option, seen) {
    if (!(isObject(option) && typeof option.value === "string" && Object.keys(option).every((key) => key === "value" || key === "label")))
      return "options are { value: string, label?: string }";
    const { value } = option;
    const twice = seen.has(value);
    seen.add(value);
    const problem = twice ? "is listed twice; values are unique" : longTextProblem("value", value) ?? textProblem("label", option.label);
    return problem === undefined ? undefined : `option "${value}" ${problem}`;
  }
  const isNonEmptyString = (value) => typeof value === "string" && value !== "";
  // `GSr`: a Link is { href, label? }.
  function linkProblem(node) {
    const { props } = node;
    if (!isObject(props)) return "Link props must be { href }";
    const { href, label, ...rest } = props;
    const [extra] = Object.keys(rest);
    if (extra !== undefined) return `Link prop "${extra}" is not allowed`;
    if (typeof href !== "string") return "Link props must be { href }";
    if (label !== undefined && typeof label !== "string") return "Link label must be a string";
    if (label?.trim() === "") return "Link label is blank (leave it out to draw the URL)";
    return CONTROL.test(label ?? "") ? "Link label holds a control character" : undefined;
  }
  // `pze`: the first thing in `tree` that `component` refuses, or undefined.
  function treeProblem(tree, component, surface) {
    const isPane = component === "Pane";
    const isAsk = component === "Ask";
    const isCommandRow = component === "CommandRow";
    const elements = SURFACE_ELEMENTS[surface];
    const count = { nodes: 0, engines: 0, scrollers: 0 };
    const beside = component === "BesidePrompt";
    function walk(node, { depth, inInline, inButton, hoverScope, inAbsolute }) {
      if (++count.nodes > NODES) return `more than ${NODES} nodes`;
      if (isCommandRow && count.engines > 0) return "something after the engine's node, which comes last in a CommandRow";
      if (typeof node === "string") {
        if (depth === 0) return "the root must be an element";
        return CONTROL.test(node) ? "a text child holds a control character (an escape sequence)" : undefined;
      }
      if (!isObject(node)) return `node is ${describe(node)}`;
      const { type, props, children } = node;
      if (inButton !== undefined && (type === "engine" || (Object.hasOwn(ELEMENT_KIND, type) && !["Text", "Box", "Image", "Svg"].includes(type))))
        return `${type === "engine" ? "engine node" : String(type)} inside ${inButton} (a Button holds strings, Text, Box, Image and a still Svg)`;
      if (type === "engine") {
        if (beside && depth > 0) return "engine node under a BesidePrompt cell";
        count.engines += 1;
        if (inInline) return "engine node inside an inline element";
        const extra = Object.keys(node).find((key) => key !== "type" && key !== "ref" && node[key] !== undefined);
        if (extra !== undefined) return `engine node takes only type and ref, not ${extra}`;
        return typeof node.ref === "string" && node.ref !== "" ? undefined : "engine node without a ref";
      }
      if (!Object.hasOwn(ELEMENT_KIND, type))
        return typeof type === "string"
          ? `"${type}" is not an element (the elements are ${Object.keys(ELEMENT_KIND).join(", ")}, from $.ui.resolve(e))`
          : `unknown element type ${describe(type)}`;
      if (inInline && ELEMENT_KIND[type] === "block") return `${type} inside an inline element`;
      if (elements !== undefined && !elements.includes(type)) return `${type} is not an element of the ${surface} surface`;
      if (component === "Placeholder") return "a tree of its own: rewrite props.text in what next(e) gets, and answer what it answers";
      if (beside && (node.hover !== undefined || !(type === "Box" || type === "Text" || type === "Client" || (type === "Image" && surface === "terminal"))))
        return `${type} in a BesidePrompt cell, which draws only Box, Text, Client and on the terminal Image, with no hover: take it out`;
      const absolute = type === "Box" && props?.position === "absolute";
      if (type === "Box" && props?.anchor !== undefined) {
        if (!beside || !absolute || inAbsolute) return 'Box prop "anchor" is for the outermost absolute Box of a BesidePrompt cell';
        if (props.top !== undefined) return 'Box prop "anchor" with "top": an anchored Box is placed by "bottom"';
      }
      if (isAsk && (node.hover !== undefined || node.press !== undefined || !["Box", "Text", "Link", "Code", "Markdown"].includes(type)))
        return `${type} in an Ask, which draws only Box, Text, Link, Code and Markdown, with no hover or press: take it out`;
      if (isCommandRow && (node.hover !== undefined || !["Box", "Text"].includes(type)))
        return `${type} in a CommandRow, which draws only Box and Text, with no hover: take it out`;
      if (node.hover !== undefined && !["Box", "Text", "Button"].includes(type)) return `${type} takes no hover; Box, Text and Button do`;
      const rule = LEAF_RULES[type];
      if (rule !== undefined || !["Box", "Text", "Link"].includes(type)) {
        const label = type === "Button" && isObject(props) ? `Button "${props.key}"` : type;
        const problem = rule?.(node);
        if (problem !== undefined) return problem;
        const held = type === "Button" && Array.isArray(children) ? children : [];
        const isCard = held.some((child) => isObject(child) && child.type !== "Text");
        for (const child of held) {
          const inner = walk(child, { depth: depth + 1, inInline: !isCard, inButton: label, hoverScope });
          if (inner !== undefined) return inner;
        }
        return undefined;
      }
      const keyed = type === "Box" && isObject(props) && props.key !== undefined;
      const scope = keyed ? "live" : hoverScope;
      if (node.hover !== undefined && scope === "none" && node.hover?.scope === undefined)
        return `${type} hover has no Box with a key around it; the nearest keyed Box is what the pointer hovers, or a scope names its group`;
      if (type === "Link") {
        const problem = linkProblem(node);
        if (problem !== undefined) return problem;
      } else if (props !== undefined) {
        if (!isObject(props)) return `${type} props is ${describe(props)}`;
        for (const [name, value] of Object.entries(props)) {
          if (type === "Box" && name === "key") continue;
          if (!PROPS_OF[type].has(name)) return `${type} prop "${name}" is not allowed`;
          if (isCommandRow && (type === "Box" || !COMMAND_ROW_TEXT.has(name))) return `${type} prop "${name}" in a CommandRow, which is one line of styled text`;
          if (typeof value !== "string" && typeof value !== "number" && typeof value !== "boolean") return `${type} prop "${name}" is ${describe(value)}`;
          const wrong = valueProblem(name, value);
          if (wrong !== undefined) return `${type} prop "${name}" ${wrong}`;
          if (inButton !== undefined && (name === "blur" || EDGE_KEYS.has(name) || (name === "position" && value === "absolute") ||
            (/^overflow[XY]$/.test(name) && value === "scroll") || (SPACE_KEYS.has(name) && typeof value === "number" && value < 0)))
            return `Box prop "${name}" ${String(value)} inside ${inButton}, which holds what draws in its place`;
          if (name === "overflowY" && (!isPane || ++count.scrollers > 1)) return 'Box prop "overflowY" is "scroll" on one Box of a Pane alone';
          if (isAsk && ((type === "Box" && !ASK_BOX.has(name)) || (typeof value === "number" && !(Number.isInteger(value) && value >= 0))))
            return `${type} prop "${name}" around the dialog`;
          if (isAsk && CONCEALING.has(name)) return `${type} prop "${name}" around the dialog`;
        }
      }
      if (children === undefined) return undefined;
      if (!Array.isArray(children)) return `${type} children is ${describe(children)}`;
      for (const child of children) {
        const inner = walk(child, { depth: depth + 1, inInline: inInline || ELEMENT_KIND[type] === "inline", inButton, hoverScope: scope, inAbsolute: inAbsolute || absolute });
        if (inner !== undefined) return inner;
      }
      return undefined;
    }
    if (!(isObject(tree) && typeof tree.type === "string")) return "something that is not a tree element";
    return walk(tree, { depth: 0, inInline: false, inButton: undefined, hoverScope: "none" });
  }
  // `tHs`: a tree the site refuses is told to the debug log and fails the hook.
  function renderCheck(result, e, below) {
    if (!(isObject(result) && typeof result.type === "string")) return "something that is not a tree element";
    if (e.component === "BesidePromptList") {
      if (result.type === "engine" && (result.ref === 0 || below.some((answer) => same(answer, result)))) return undefined;
      return "a tree of its own: hide or reorder in what next(e) gets, and answer what it answers";
    }
    const problem = treeProblem(result, e.component, e.surface);
    if (problem === undefined) return undefined;
    log(`ui.render (${e.component}): a hook returned a tree that does not validate (${problem})`, "warn");
    return `a tree ${e.component} refuses: ${problem}`;
  }
  // The plugin whose hook drew a pressable element, a Client, an Image or a
  // Raster is stamped on it (`press.plugin`, `client.plugin`, ...). A Box or
  // Text root carries `part: { plugin }` naming the hook's plugin (`TTc`,
  // 2.1.337 @325154900); an inner Box or Text keeps another plugin's part
  // only as often as what next(e) handed back holds it (`Xi`/`fqn`
  // @325151063, counted by `ATc` @325148689), and a keyed Markdown keeps the
  // part next(e) drew it with (`kTc`), its own plugin's otherwise. A part on
  // any other element is dropped (`ko`).
  const isSpan = (node) => node.type === "Box" || node.type === "Text";
  const partOf = (node) => (isObject(node.part) ? node.part.plugin : undefined);
  const isKeyedMarkdown = (node) => node.type === "Markdown" && !isObject(node.press) && isObject(node.props) && typeof node.props.key === "string";
  // `aze`: each element of a tree, not reaching under a pressable field, a
  // Client, an Image or a Raster.
  function treeNodes(tree) {
    const nodes = [];
    const visit = (node) => {
      if (!isObject(node)) return;
      nodes.push(node);
      if (Array.isArray(node.children) && !["Input", "Select", "Markdown", "Client", "Image", "Raster"].includes(node.type)) node.children.forEach(visit);
    };
    visit(tree);
    return nodes;
  }
  function stampTree(tree, plugin, fromBelow = []) {
    const parts = new Map();
    const markdown = new Set();
    for (const handed of fromBelow) {
      for (const node of treeNodes(handed)) {
        const owner = partOf(node);
        if (isSpan(node) && typeof owner === "string" && owner !== "") parts.set(owner, (parts.get(owner) ?? 0) + 1);
        else if (node.type === "Markdown" && typeof owner === "string" && isObject(node.props) && typeof node.props.key === "string") markdown.add(`${owner}\u0000${node.props.key}`);
      }
    }
    const walk = (node) => {
      if (!isObject(node) || node.type === "engine") return node;
      let out = node;
      const set = (key, value) => {
        if (out === node) out = { ...node };
        out[key] = value;
      };
      if (isSpan(node)) {
        if ("part" in node) {
          const owner = partOf(node);
          const left = typeof owner === "string" ? parts.get(owner) ?? 0 : 0;
          if (owner === plugin) set("part", { plugin });
          else if (typeof owner !== "string" || owner === "" || left < 1) {
            const { part, ...rest } = node;
            out = rest;
          } else {
            parts.set(owner, left - 1);
            set("part", { plugin: owner });
          }
        }
      } else if (isKeyedMarkdown(node)) {
        const owner = partOf(node);
        set("part", { plugin: typeof owner === "string" && markdown.has(`${owner}\u0000${node.props.key}`) ? owner : plugin });
      } else if ("part" in node) {
        const { part, ...rest } = node;
        out = rest;
      }
      for (const slot of ["press", "client", "image", "raster"]) {
        if (isObject(node[slot]) && node[slot].plugin === "") set(slot, { ...node[slot], plugin });
      }
      if (Array.isArray(node.children)) {
        const children = node.children.map(walk);
        if (children.some((child, index) => child !== node.children[index])) set("children", children);
      }
      return out;
    };
    const out = walk(tree);
    return isObject(out) && isSpan(out) && out.part === undefined ? { ...out, part: { plugin } } : out;
  }
  // The closures a drawing holds (`press.handle`), by instance: kept for its
  // lifetime, the drawing that replaces it taking their place.
  const drawings = new Map();
  function keepPresses(input, tree) {
    const held = new Map();
    const visit = (node) => {
      if (!isObject(node)) return;
      const run = typeof node.onPress === "function" ? node.onPress : typeof node.onEvent === "function" ? node.onEvent : undefined;
      if (isObject(node.press) && run !== undefined) {
        const key = node.props?.key;
        // `admits` (@334024335): a Select takes only a value it lists.
        const options = node.type === "Select" && Array.isArray(node.props?.options) ? node.props.options.map((option) => option?.value) : undefined;
        held.set(`${node.press.plugin}\u0000${key}`, { run, type: node.type, plugin: node.press.plugin, ...(options !== undefined && { options }) });
      }
      if (Array.isArray(node.children)) node.children.forEach(visit);
    };
    visit(tree);
    drawings.set(`${input.component}\u0000${input.requestId}`, held);
  }
  // Whether a dispatch the person's own input started is running (`kO`'s
  // `rootEvent`: `ui.press`, `ui.input`, `ui.select`); a pane opened or a
  // view switched while it runs is the person's own.
  let personDepth = 0;
  // Each such dispatch is a person frame of its own (`OTo`'s `at`); a
  // module consents a prompt once per frame (`EUe`/`Jbt` @337295839: the
  // frame must be later than the module's last consent).
  let personSeq = 0;
  const consentedAt = new WeakMap();
  const PERSON_EVENTS = ["ui.press", "ui.input", "ui.select"];
  // `yj`/`en`, `lj`, `xj`, `ecc`: what a `ui.key` keeps, and the actions a
  // hook may swap a key's for, at the prompt and elsewhere.
  const KEY_PINNED = ["component", "requestId", "plugin", "key", "ctrl", "shift", "meta"];
  const PROMPT_ACTIONS = /^(chat:(newline|undo)|history:search|autocomplete:(next|previous|dismiss)|scroll:(lineUp|lineDown|pageUp|pageDown|top|bottom))$/;
  const SITE_ACTIONS = /^(abovePrompt:(next|previous|highlightNext|highlightPrevious)|pane:(scrollUp|scrollDown|pageUp|pageDown|top|bottom|grow|shrink))$/;
  const keyActionTaken = (component, action) => typeof action === "string" && (component === "Prompt" ? PROMPT_ACTIONS : SITE_ACTIONS).test(action);
  // `Cwt`: a pane's id (`Zr`, 64).
  const paneIdProblem = (id) => (typeof id === "string" && id.length <= 64 && /^[A-Za-z0-9_-]+$/.test(id) ? undefined : "id is 1 to 64 of letters, digits, _ or -");
  // The props a hook may not rewrite at a site: every one of an `Ask` and
  // a `CommandRow`, the facts beside `Placeholder`'s text, a pane's seat.
  const READ_ONLY_PROPS = {
    Placeholder: ["sessionId", "file"],
    BesidePrompt: ["maxColumns", "floatRows", "floatColumns", "isWorking", "view"],
    Pane: ["title", "isFocused", "isPromptCovered", "bodyColumns", "placement", "anchoredEdges", "scroll", "view"],
  };
  function renderPropsProblem(passed, received) {
    const { component } = received;
    if (!isObject(passed.props)) return "no { props } (an object)";
    if (component === "BesidePromptList") {
      const left = new Set(received.props.plugins);
      if (!Array.isArray(passed.props.plugins) || !passed.props.plugins.every((name) => left.delete(name)))
        return "a plugin the hook was not handed (a rewrite drops or reorders them)";
    }
    if (component === "Ask" || component === "CommandRow")
      return same(passed.props, received.props) ? undefined : `a changed props (every prop of ${component} is read-only)`;
    const changed = (READ_ONLY_PROPS[component] ?? []).find((key) => !same(passed.props[key], received.props[key]));
    if (changed !== undefined) return `a changed props.${changed} (read-only)`;
    if (component === "Placeholder" && !(passed.props.text === null || typeof passed.props.text === "string"))
      return "a props.text that is neither a string nor null";
    return undefined;
  }
  // `Qe` (@324908704): a rewrite of a field's input keeps the plugin that
  // drew it and the instance it was drawn in, and names a surface.
  function drawnElementProblem(passed, received) {
    if (passed.plugin !== received.plugin) return "a plugin other than the one that drew the element";
    if (typeof passed.element !== "string") return "no { element }";
    if (typeof passed.component !== "string") return "no { component }";
    if (passed.requestId !== received.requestId) return "a requestId other than the instance the element was drawn in";
    if (!Object.hasOwn(SURFACE_ELEMENTS, passed.surface)) return "no { surface } naming a surface";
    return passed.link !== undefined ? "a { link } on a press that had none" : undefined;
  }
  // `turn.step`'s chunks (2.1.337 `MFi`, `ef`, `tf`, `of`, `awr`, `rf`, `nf`
  // @324936284): what a hook yields is a chunk of a known kind; an engine
  // chunk is one its link pulled, passed on once; a tool's id is used once
  // a step.
  const STOP_REASONS = ["end_turn", "max_tokens", "stop_sequence", "tool_use", "pause_turn", "compaction", "refusal", "model_context_window_exceeded"];
  const EFFORTS = ["low", "medium", "high", "xhigh", "max"]; // `tl`
  const isUsage = (usage) =>
    isObject(usage) &&
    [usage.input_tokens, usage.output_tokens, usage.cache_read_input_tokens, usage.cache_creation_input_tokens].every((count) => Number.isFinite(count)) &&
    [usage.ephemeral_5m_input_tokens, usage.ephemeral_1h_input_tokens].every((count) => count === undefined || Number.isFinite(count));
  function chunkLacks(chunk) {
    const indexed = typeof chunk.index === "number" && chunk.index >= 0;
    switch (chunk.kind) {
      case "text":
      case "thinking":
        return indexed && typeof chunk.text === "string" ? undefined : "{ index, text }";
      case "tool":
        return indexed && typeof chunk.id === "string" && /^[\w-]+$/.test(chunk.id) && typeof chunk.name === "string" ? undefined : "{ index, id, name } (an id of letters, digits, _ or -)";
      case "input":
        return indexed && typeof chunk.json === "string" ? undefined : "{ index, json } (json a string)";
      case "stop": {
        const reason = chunk.stopReason === null || STOP_REASONS.includes(chunk.stopReason);
        const usage = chunk.usage === null || isUsage(chunk.usage);
        return reason && usage ? undefined : "{ stopReason, usage } (usage null, or its four token counts, and any lifetime count a number)";
      }
      case "engine":
        return typeof chunk.ref === "number" ? undefined : "ref (pass engine chunks on unchanged)";
      default:
        return "known kind (text, thinking, tool, input, stop, engine)";
    }
  }
  function chunkProblem(chunk) {
    if (!isObject(chunk)) return `no kind (a chunk is an object; got ${chunk === null ? "null" : typeof chunk})`;
    const lacks = chunkLacks(chunk);
    return lacks === undefined ? undefined : `kind ${String(chunk.kind)} but no ${lacks}`;
  }
  function stepChunks() {
    const pulled = new Map();
    const passed = new Set();
    const ids = new Set();
    const refOf = (chunk) => (isObject(chunk) && typeof chunk.ref === "number" && typeof chunk.kind === "string" ? [chunk.ref, chunk.kind] : undefined);
    return {
      pulled: (chunk) => {
        const ref = refOf(chunk);
        if (ref !== undefined) pulled.set(ref[0], ref[1]);
      },
      yielded: (chunk, isPulled) => {
        const problem = isPulled ? undefined : chunkProblem(chunk);
        if (problem !== undefined) return problem;
        const ref = refOf(chunk);
        if (ref?.[1] === "engine") {
          if (pulled.get(ref[0]) !== "engine") return "kind engine but a ref this link never pulled as an engine chunk (pass engine chunks on unchanged)";
          if (passed.has(ref[0])) return "kind engine but a ref already passed on (pass each on once)";
          passed.add(ref[0]);
          return undefined;
        }
        const id = isObject(chunk) && chunk.kind === "tool" && typeof chunk.id === "string" ? chunk.id : undefined;
        if (id === undefined) return undefined;
        if (ids.has(id)) return `kind tool but an id this step already used (${id})`;
        ids.add(id);
        return undefined;
      },
    };
  }
  // `yi` (2.1.337 @324508513): JSON with every object's keys sorted (`f`);
  // a value that cannot be written reads as unserializable.
  const sortedJson = (value) => {
    try {
      return JSON.stringify(value, (_key, item) => (isObject(item) ? Object.fromEntries(Object.keys(item).sort().map((key) => [key, item[key]])) : item));
    } catch {
      return undefined;
    }
  };
  const metaBlock = (block) => isObject(block) && isObject(block._meta); // `iwr`
  const listed = (result) => Array.isArray(result) && result.length > 0; // `Ya`
  const withoutMeta = (blocks) => blocks.map((block) => {
    if (!metaBlock(block)) return block;
    const { _meta: _dropped, ...rest } = block;
    return rest;
  }); // `Ja`
  // `Ga`: a `_meta` entry as `[key, value]`, the key alone when unwritable.
  const metaEntryKey = (entry) => sortedJson(entry) ?? `\u0000unserializable:${entry[0]}`;
  // `swr` (2.1.337 @324929353): a hook that changed a list result does not
  // carry the `_meta` entries the results beneath it set; an entry the hook
  // gave a value of its own stays.
  function metaCarriedOff(result, belowResults) {
    const lists = belowResults.filter(listed);
    const carried = lists.flatMap((list) => list.filter(metaBlock));
    if (carried.length === 0 || !listed(result) || !result.some(metaBlock) || lists.some((list) => same(withoutMeta(result), withoutMeta(list)))) return result;
    const seen = new Set(carried.flatMap((block) => Object.entries(block._meta).map(metaEntryKey)));
    return result.map((block) => {
      if (!metaBlock(block)) return block;
      const { _meta: meta, ...rest } = block;
      const kept = Object.entries(meta).filter((entry) => !seen.has(metaEntryKey(entry)));
      return kept.length > 0 ? { ...rest, _meta: Object.fromEntries(kept) } : rest;
    });
  }
  // `No.stripResult` (`Ua`, then `swr`): a read-only mark stands only as
  // the run beneath gave it; a changed list result drops the `_meta`
  // entries carried from beneath.
  function toolCallStrip(result, below) {
    const { isReadOnly: _isReadOnly, ...stripped } = result;
    let r = stripped;
    if (r.deny === undefined && r.ref !== undefined) {
      const from = below.findLast((made) => made.ref === r.ref);
      if (from !== undefined && from.isReadOnly === true && (r.result === undefined || same(r.result, from.result))) r = { ...r, isReadOnly: true };
    }
    const kept = metaCarriedOff(r.result, below.map((made) => made.result));
    return r.deny !== undefined || kept === r.result ? r : { ...r, result: kept };
  }
  // `CN`'s pieces (2.1.337 @324925716): the spawn's identity and its
  // parent are pinned (`PFi`); a resumed agent, a workflow agent, a
  // teammate and a fork no tool call started take only some rewrites
  // (`Ao`), the rest restored (`Ha`) and told as unapplied (`La`).
  const SPAWN_PINNED = ["tool_use_id", "name", "fork", "isTeammate", "workflow", "resume", "parentModel", "permissionMode", "parentAgentId", "provider"];
  const SPAWN_KEPT = ["isTeammate", "workflow", "resume", "parentAgentId", "provider"];
  function spawnKind(received) {
    if (received.resume !== undefined) return { keys: ["prompt", "description", "subagentType", "model", "background", "cwd"], kind: "resume" };
    if (received.workflow !== undefined) return { keys: ["description", "subagentType", "background", "cwd"], kind: "workflow" };
    if (received.isTeammate === true) return { keys: ["background", "cwd"], kind: "teammate" };
    if (received.fork && received.tool_use_id === "") return { keys: ["background", "cwd"], kind: "fork" };
    return undefined;
  }
  function spawnRestored(passed, received) {
    const kind = spawnKind(received);
    if (kind === undefined || !kind.keys.some((key) => !same(passed[key], received[key]))) return passed;
    return Object.assign({ ...passed }, ...kind.keys.map((key) => ({ [key]: received[key] })));
  }
  function spawnUnapplied(passed, received) {
    const kind = spawnKind(received);
    if (kind === undefined) return undefined;
    const named = kind.keys.filter((key) => Object.hasOwn(passed, key) && !same(passed[key], received[key])).map((key) => `\`${key}\``);
    if (named.length === 0) return undefined;
    const many = named.length > 1;
    const keys = named.join(", ");
    switch (kind.kind) {
      case "fork": return `${keys} ${many ? "do" : "does"} not apply to a fork no tool call started`;
      case "resume": return `${keys} ${many ? "were" : "was"} ignored: a hook can only refuse a resumed agent's run`;
      case "teammate": return `${keys} ${many ? "do" : "does"} not apply to a teammate`;
      case "workflow": return `${keys} ${many ? "do" : "does"} not apply to a workflow agent`;
    }
    return undefined;
  }
  // `_a`: a rewrite keeps the spawn's arguments the Agent tool takes.
  function spawnArgumentProblem(passed, received) {
    const { prompt, model, cwd } = passed;
    return [
      ["prompt", typeof prompt === "string" && prompt.trim() !== "", "no { prompt } (a non-empty string)"],
      ["description", typeof passed.description === "string", "a description that is not a string"],
      ["subagentType", typeof passed.subagentType === "string", "a subagentType that is not a string"],
      ["model", model === undefined || typeof model === "string", "a model that is neither a string nor undefined"],
      ["background", typeof passed.background === "boolean", "a background that is not a boolean"],
      ["cwd", cwd === undefined || isAbsolute(cwd), "a cwd that is not an absolute path"],
    ].find(([key, isKept]) => !isKept && passed[key] !== received[key])?.[2];
  }
  // `wYe`: a result that is `shape`, or `{ deny }`, never both.
  function shapeOrDeny(result, shape, isShaped) {
    if (result.deny === undefined) return isShaped(result) ? undefined : `neither ${shape} nor { deny }`;
    return typeof result.deny === "string" ? (isShaped(result) ? `a deny beside ${shape}` : undefined) : "a deny that is not a string";
  }
  const SITES = {
    "tool.call": {
      restoreArgument: (passed, received) => restore(["agentId", "$shadowed"], passed, received),
      checkArgument: (passed, received) => pinnedChange(TOOL_PINNED, passed, received),
      check: resultObject((result, e, below) => {
        if (result.deny === undefined) {
          if (!Object.hasOwn(result, "result")) return "neither { result } nor { deny }";
          return contextProblem(result.context) ?? contextKept(result.context, below.filter((made) => made.deny === undefined).map((made) => made.context));
        }
        if (typeof result.deny !== "string") return "a deny that is not a string";
        return Object.hasOwn(result, "result") ? "a deny beside { result }" : undefined;
      }),
      isLateRefusal: (result, below) => result.deny !== undefined && below.some((made) => made.deny === undefined) && !below.some((made) => made.deny === result.deny),
      stripResult: toolCallStrip,
    },
    "prompt.submit": {
      // `Vj` (2.1.337 @324904308): the attachments are the engine's
      // (`io(["attachments"])`): whatever a hook passes down for them, the
      // hooks beneath read the engine's list.
      restoreArgument: (passed, received) => {
        const { attachments: _attachments, ...kept } = restore(["command", "isMeta", "origin", "wait"], passed, received);
        return Object.hasOwn(received, "attachments") ? { ...kept, attachments: received.attachments } : kept;
      },
      checkArgument: (passed, received) =>
        typeof passed.text !== "string" ? "no { text }"
          : passed.wait !== received.wait ? (typeof passed.wait === "boolean" ? "a wait the engine did not set (whether the prompt waits its turn is the user's; a hook carries it as received)" : "no { wait }")
            : !same(passed.origin, received.origin) ? "an origin other than the engine set (next(e) passes e.origin on)"
              : pinnedChange(["command", "isMeta"], passed, received) ?? contextProblem(passed.context),
      settle: (result) => (typeof result.drop === "string" ? { drop: result.drop } : result),
      check: resultObject((result, e, below) => {
        if (result.drop === undefined) {
          if (typeof result.text !== "string") return "neither { text } nor { drop }";
          if (result.origin !== undefined && !same(result.origin, e.origin))
            return "an origin the engine did not set (a hook may leave the origin out of its answer, or answer it as received; it may not set one)";
          return contextProblem(result.context);
        }
        return typeof result.drop === "string" ? afterNext("drop", result, below) : "a drop that is not a string";
      }),
    },
    "session.start": {
      checkArgument: (passed) => (typeof passed.cwd === "string" ? undefined : "no { cwd }"),
      check: resultObject((result) => (typeof result.cwd === "string" ? undefined : "no { cwd }")),
    },
    // `wI`: the loop a turn runs in is pinned.
    "turn.start": {
      restoreArgument: (passed, received) => restore(["agentId"], passed, received),
      checkArgument: (passed, received) =>
        typeof passed.turnId !== "string" ? "no { turnId }"
          : passed.agentId === received.agentId ? undefined : "a changed agentId (the loop the turn runs in is pinned)",
      check: resultObject((result) => (typeof result.turnId === "string" ? undefined : "no { turnId }")),
    },
    // `bI`: what the turn answered, and who rewrote it (`by`).
    "turn.complete": {
      restoreArgument: (passed, received) => restore(["agentId", "answer"], passed, received),
      checkArgument: (passed, received) =>
        typeof passed.answer !== "string" ? "no { answer }"
          : passed.agentId === received.agentId ? undefined : "a changed agentId (the loop the turn ran in is pinned)",
      check: resultObject((result) => (typeof result.text === "string" ? undefined : "no { text }")),
      sign: (result, e, below, plugin) => {
        const last = below[below.length - 1];
        const by = [...new Set([...(last?.by ?? []), ...(result.text !== (last?.text ?? e.answer) ? [plugin] : [])])];
        const { by: _by, ...rest } = result;
        return by.length === 0 ? rest : { ...rest, by };
      },
    },
    // `TI` (@324937858): the loop the step runs in is pinned; a rewrite may
    // name another model or effort. The result answers for this step.
    "turn.step": {
      restoreArgument: (passed, received) => restore(["agentId"], passed, received),
      checkArgument: (passed, received) => {
        const pinned = pinnedChange(["turnId", "index", "messageCount", "agentId"], passed, received);
        if (pinned !== undefined) return pinned;
        if (!(typeof passed.model === "string" && passed.model.trim() !== "")) return "no { model } (a non-empty model name)";
        const { effort } = passed;
        return effort === undefined || effort === received.effort || EFFORTS.includes(effort)
          ? undefined
          : `an effort that is not one of ${EFFORTS.join(", ")} (a number is internal-only)`;
      },
      check: resultObject((result, e) => {
        if (!(result.turnId === e.turnId && result.index === e.index)) return "a { turnId, index } other than the step it answers for";
        if (!(typeof result.answer === "string" && Array.isArray(result.toolUses))) return "no { answer, toolUses }";
        return result.serverToolUses === undefined || Array.isArray(result.serverToolUses) ? undefined : "a serverToolUses that is not a list";
      }),
      chunkChecker: stepChunks,
    },
    // `Xv`, `Jv`, `qv` (chunk 154 @324916764): the session's end, its state,
    // and a Stop; what each carries is pinned.
    "session.end": {
      checkArgument: (passed, received) => pinnedChange(["reason", "sessionId", "resume"], passed, received),
      check: resultObject((result) => (typeof result.sessionId === "string" ? undefined : "no { sessionId }")),
    },
    "session.state": {
      checkArgument: (passed, received) => pinnedChange(["status", "waitingFor"], passed, received),
      check: resultObject((result) => (typeof result.status === "string" ? undefined : "no { status }")),
    },
    "session.stop": {
      restoreArgument: (passed, received) => restore(["source", "via"], passed, received),
      checkArgument: (passed, received) => pinnedChange(["isTurnRunning", "source", "via"], passed, received),
      check: resultObject((result) => (typeof result.isTurnRunning === "boolean" ? undefined : "no { isTurnRunning }")),
    },
    // `Vv` (@324917339): what a measure carries is pinned, a dropped
    // `promptCache` restored; the answer names what changed.
    "session.measure": {
      restoreArgument: (passed, received) => restore(["promptCache"], passed, received),
      checkArgument: (passed, received) => pinnedChange(["context", "rateLimits", "cost", "promptCache", "changed"], passed, received),
      check: resultObject((result) => (Array.isArray(result.changed) ? undefined : "no { changed }")),
    },
    "ui.status": { checkArgument: (passed) => (passed.text === undefined || typeof passed.text === "string" ? undefined : "a text that is not a string") },
    "ui.toast": { checkArgument: (passed) => (typeof passed.text === "string" ? undefined : "no { text }") },
    // `op` (@324884202): a hook that keeps a line's text keeps its note for
    // an agent; one that rewrites the text drops the note.
    "ui.log": {
      checkArgument: (passed, received) =>
        passed.agentNote === undefined || (passed.text !== received.text && Reflect.deleteProperty(passed, "agentNote"))
          ? undefined
          : pinnedChange(["agentNote"], passed, received),
    },
    // `ui.offer` (chunk 154 @324947421): what is offered is pinned; the
    // answer says whether it shows.
    "ui.offer": {
      checkArgument: (passed, received) => pinnedChange(["kind", "place", "id"], passed, received),
      check: resultObject((result) => (typeof result.isShown === "boolean" ? undefined : "no { isShown } (a boolean)")),
    },
    // `Txo` (chunk 154 @324868004): a drawing at a render site. The
    // envelope is the engine's; what a hook answers is a tree the component
    // takes, its pressable elements stamped with the hook's plugin.
    "ui.render": {
      restoreArgument: (passed, received) => {
        const out = restore(["plugin"], passed, received);
        if (received.component !== "AskUserQuestion" || !isObject(out.props) || !isObject(received.props)) return out;
        const props = restore(["tool_use_id"], out.props, received.props);
        return props === out.props ? out : { ...out, props };
      },
      checkArgument: (passed, received) =>
        pinnedChange(["surface", "component", "requestId", "plugin", "viewport"], passed, received) ?? renderPropsProblem(passed, received),
      check: renderCheck,
      sign: (result, e, below, plugin) => stampTree(result, plugin, below),
    },
    // `OFi` (@324897313): a key, its site and what it is bound to are
    // pinned; a hook may swap the action for one the site takes. 50 ms.
    "ui.key": {
      budgetMs: 50,
      restoreArgument: (passed, received) => restore([...KEY_PINNED, "action", "isEarly"], passed, received),
      checkArgument: (passed, received) =>
        pinnedChange(KEY_PINNED, passed, received) ??
        (passed.action === received.action || keyActionTaken(received.component, passed.action) ? undefined : `an action a key at ${received.component} cannot be rewritten to`),
    },
    // A press of a drawn element: whose, which and where are the engine's;
    // core runs the element's closure and answers `{ element }`.
    "ui.press": {
      checkArgument: (passed, received) =>
        pinnedChange(["plugin", "element", "component", "requestId", "surface"], passed, received) ??
        (Object.hasOwn(passed, "link") === Object.hasOwn(received, "link") ? undefined : "a link added or dropped (a hook may rewrite its href)"),
      check: resultObject((result) => (typeof result.element === "string" ? undefined : "no { element }")),
    },
    // `wo("ui.input", ea)` (2.1.337 @324911995): the field's plugin and
    // instance and the kind of input are the engine's; a hook may rewrite
    // the value; core runs the field's closure and answers `{ element, value }`.
    "ui.input": {
      checkArgument: (passed, received) =>
        drawnElementProblem(passed, received) ??
        (passed.kind !== received.kind ? `a kind other than the ${received.kind} it was given` : typeof passed.value === "string" ? undefined : "no { value } string"),
      check: resultObject((result) => (typeof result.element === "string" && typeof result.value === "string" ? undefined : "no { element, value }")),
    },
    // `wo("ui.select", ia)` (@324912313).
    "ui.select": {
      checkArgument: (passed, received) =>
        drawnElementProblem(passed, received) ?? (typeof passed.value === "string" ? undefined : "no { value } string"),
      check: resultObject((result) => (typeof result.element === "string" && typeof result.value === "string" ? undefined : "no { element, value }")),
    },
    // `dj`, `mj` (@324895663): the pane opened or closed is pinned.
    "ui.open": {
      checkArgument: (passed, received) => (passed.id !== received.id ? "a changed id (the pane being opened; next(e) passes it on)" : undefined),
    },
    "ui.close": {
      checkArgument: (passed, received) => {
        const usable = paneIdProblem(passed.id);
        if (usable !== undefined) return `an unusable id: ${usable}`;
        if (passed.id !== received.id) return "a changed id (the pane being closed; next(e) passes it on)";
        if (passed.origin === undefined) return "no origin (next(e) passes e.origin on; a rewrite spreads it: next({ ...e, id }))";
        return same(passed.origin, received.origin) ? undefined : "a changed origin (whose close it is is the engine's)";
      },
    },
    // `Y_`: the variable a call reads is pinned.
    "env.get": { checkArgument: (passed, received) => pinnedChange(["name"], passed, received) },
    // `z_` (@324893710): the variable written is pinned; a hook may change
    // the value; core answers `{}` or `{ deny }`.
    "env.set": { checkArgument: (passed, received) => pinnedChange(["name"], passed, received) },
    // `iI` (2.1.337 @324930991): the tool, its input and the call are the
    // question, pinned (`Ho`); `Va` keeps the verdict's keys, and an answer
    // with `decider: "person"` is the hook's own ask; `Ma` carries the
    // question's ceiling; `Za`/`Io` name the plugin an ask came from.
    "tool.check": {
      restoreArgument: (passed, received) => restore(["tool_use_id", "agentId", "ceiling", "isCeilingUnread", "op", "approver", "isReadOnly"], passed, received),
      checkArgument: (passed, received) => {
        const changed = ["tool", "input", "tool_use_id", "agentId", "ceiling", "isCeilingUnread", "op", "approver", "isReadOnly"].find((key) => !same(passed[key], received[key]));
        return changed === undefined ? undefined
          : `a changed ${changed} (the tool, its input and the call are the question and are pinned; a hook answers { decision }, it does not ask about another call)`;
      },
      settle: ({ decision, reason, rule, hook, setting, plugin, decider }) => ({
        decision,
        ...(reason !== undefined && { reason }),
        ...(rule !== undefined && { rule }),
        ...(hook !== undefined && { hook }),
        ...(setting !== undefined && { setting }),
        ...(plugin !== undefined && { plugin }),
        ...(decider === "person" && { plugin: "" }),
      }),
      restoreResult: (result, below, e) => {
        const { ceiling: _own, ...rest } = result;
        const ceiling = e?.ceiling ?? below.find((made) => made?.ceiling !== undefined)?.ceiling;
        return ceiling === undefined ? rest : { ...rest, ceiling };
      },
      check: resultObject((result) => {
        if (!DECISIONS.includes(result.decision)) return `no { decision } (one of ${DECISIONS.join(", ")})`;
        return [result.reason, result.rule, result.hook, result.setting].every((item) => item === undefined || typeof item === "string")
          ? undefined : "a reason, rule, hook or setting that is not a string";
      }),
      sign: (result, e, below, plugin) => {
        const { plugin: own, ...rest } = result;
        if (rest.decision !== "ask") return rest;
        const KEYS = ["decision", "reason", "rule", "hook", "setting"];
        const matching = below.filter((made) => KEYS.every((key) => made?.[key] === rest[key]));
        const from = matching.find((made) => made.plugin === own) ?? matching[0];
        const by = from !== undefined && own !== "" ? from.plugin : plugin;
        return by === undefined ? rest : { ...rest, plugin: by };
      },
    },
    // `CN` (2.1.337 @324925716): a spawn's hooks may rewrite what the
    // Agent tool takes, as the spawn's kind allows; they answer `{ model }`
    // (what started) or `{ deny }`.
    "agent.spawn": {
      unappliedArgument: spawnUnapplied,
      restoreArgument: (passed, received) => spawnRestored(restore(SPAWN_KEPT, passed, received), received),
      checkArgument(passed, received) {
        const changed = SPAWN_PINNED.find((key) => !same(passed[key], received[key]));
        if (changed !== undefined) return `a changed ${changed} (the identity of the spawn and its parent is pinned; a rewrite keeps ${SPAWN_PINNED.join(", ")})`;
        return spawnArgumentProblem(passed, received);
      },
      check: resultObject((result, e, below) => shapeOrDeny(result, "{ model }", (made) => typeof made.model === "string") ?? afterNext("deny", result, below)),
    },
    // `Qv` (2.1.337 @324919322): a read's source is pinned and its layers
    // the engine's; a hook answers `{ value }` holding a settings object,
    // and an answer without a key the merge beneath held stands, that key
    // unset for the reader (`ya`).
    "settings.read": {
      restoreArgument: (passed, received) => ({
        ...passed,
        ...(received.source !== undefined && passed.source === undefined && { source: received.source }),
        layers: received.layers,
      }),
      checkArgument: (passed, received) => (passed.source === received.source ? undefined : "a changed source (pinned: the layers are that read's)"),
      check: resultObject((result) => shapeOrDeny(result, "{ value } holding a settings object", (made) => isObject(made.value))),
      keptResult(result, e, below) {
        if (result.deny !== undefined) return undefined;
        const value = result.value;
        const beneath = below.at(-1)?.value ?? Object.fromEntries((e.layers ?? []).flatMap((layer) => Object.entries(layer.settings)));
        const missing = Object.keys(beneath).filter((key) => !Object.hasOwn(value, key));
        return missing.length === 0 ? undefined : { kept: result, why: `an answer without ${missing.join(", ")}: unset for the reader` };
      },
    },
    // `ModelCompleteInput.from` (d.ts 337→339): whether the call continues a
    // conversation is the caller's; a hook that adds or drops `from` is
    // refused.
    "model.complete": {
      checkArgument: (passed, received) => ((passed.from === undefined) === (received.from === undefined) ? undefined
        : `${received.from === undefined ? "an added" : "a dropped"} from (whether the call continues a conversation is the caller's; a rewrite keeps it)`),
    },
    // `MI`, `DI`, `$I`, `KI`, `UI` (chunk 154 @324941861-324944267): what a
    // version control system answers, its input pinned.
    "vcs.detect": {
      checkArgument: (passed, received) => pinnedChange(["path"], passed, received),
      // `MI.settle`: the answer's own keys, its `remote` shown as `dwr`
      // shows one (no credentials, query or fragment; null where it could
      // show a password).
      settle: (result) => {
        if (!isObject(result)) return result;
        const { vcs, root, mainRoot, revision, branch, defaultBranch, remote } = result;
        const shown = typeof remote === "string" ? hostAnswer(G.__op("engine", "vcs.remote", { url: remote })) : remote;
        return { vcs, root, mainRoot, revision, branch, defaultBranch, remote: shown };
      },
      check: (result, e, below) => (result === null ? undefined : resultObject(workingCopyProblem)(result, e, below)),
    },
    "vcs.diff": {
      checkArgument: (passed, received) => pinnedChange(VCS_DIFF_KEYS, passed, received),
      check: resultObject(({ base, files, unknown }) => {
        if (unknown !== undefined) return unknown === null || isLabel(unknown) ? undefined : "no { unknown } (the reason, or null)";
        const listed = Array.isArray(files) && files.every((file) => isLabel(file?.path) && (file.renamedFrom === null || isLabel(file.renamedFrom)) &&
          isCount(file.added) && isCount(file.removed) && typeof file.isBinary === "boolean" && typeof file.isUntracked === "boolean" &&
          (file.patch === undefined || typeof file.patch === "string")) && new Set(files.map((file) => file.path)).size === files.length;
        return isLabel(base) && listed ? undefined : "no { base, files } (a label, and each changed file once)";
      }),
    },
    "vcs.list": {
      checkArgument: (passed, received) => pinnedChange(["path"], passed, received),
      check: (result) => (Array.isArray(result) ? result.map((copy) => listedCopyProblem(Object(copy), [])).find((problem) => problem !== undefined) : "something that is not a list of { path, vcs }"),
    },
    "vcs.isolate": {
      checkArgument: (passed, received) => pinnedChange(["name", "from", "for", "agentId", "parentAgentId", "base"], passed, received),
      check: resultObject((result, e, below) => {
        if (result.deny !== undefined) return typeof result.deny === "string" && result.deny !== "" ? afterNext("deny", result, below) : "a deny that is not a non-empty string";
        return listedCopyProblem(result, below);
      }),
    },
    "vcs.status": {
      checkArgument: (passed, received) => pinnedChange(["path", "name", "vcs", "since", "agentId"], passed, received),
      check: resultObject((result) => {
        if (result.unknown === undefined) return statusProblem(result);
        if (typeof result.unknown !== "string") return "an unknown that is not a string";
        return result.changes === undefined ? undefined : "an unknown beside { changes }";
      }),
    },
    "vcs.release": {
      checkArgument: (passed, received) => pinnedChange(["path", "name", "vcs", "agentId", "isDiscard", "reason"], passed, received),
      check: resultObject((result, e, below) => {
        if (result.kept === undefined) {
          if (result.isReleased !== true) return "neither { isReleased: true } nor { kept }";
          return result.note === undefined || typeof result.note === "string" ? undefined : "a note that is not a string";
        }
        if (typeof result.kept !== "string") return "a kept that is not a string";
        return result.isReleased === undefined ? afterNext("kept", result, below) : "a kept beside { isReleased }";
      }),
    },
    // `M_` (chunk 154 @324890945): a slash command the engine resolved; its
    // args rewrite, its answer may stand in its place.
    "command.run": {
      restoreArgument: (passed, received) => restore(["presentation"], passed, received),
      checkArgument: (passed, received) => {
        if (passed.command !== received.command) return "a changed command (the engine runs the one it resolved)";
        if (pinnedChange(["presentation"], passed, received) !== undefined) return "a changed presentation (pinned: where the answer shows is a fact)";
        if (typeof passed.args !== "string") return "no { args } (a string)";
        return same(passed.origin, received.origin) ? undefined : "an origin other than the engine set (next(e) passes e.origin on)";
      },
      settle: (result) => ({
        text: result.text,
        ...(result.context !== undefined && { context: isTextList(result.context) ? result.context : NOT_TEXTS }),
        ref: result.ref,
        ...(result.exitCode !== undefined && { exitCode: result.exitCode }),
        ...(result.isTextDisplayOnly === true && { isTextDisplayOnly: true }),
      }),
      // `Rp`: an answer without a context keeps the one its run gave.
      restoreResult: (result, below) => {
        if (result.context !== undefined) return result;
        const context = (below.find((made) => made.ref !== undefined && made.ref === result.ref) ?? below[below.length - 1])?.context;
        return context === undefined ? result : { ...result, context };
      },
      // `LEe(trace, "text", …)`: the plugins whose answer set the text, read
      // by the site to sign it.
      sign: (result, e, below, plugin) => {
        const last = below[below.length - 1];
        const by = [...new Set([...(last?.by ?? []), ...(result.text !== undefined && result.text !== last?.text ? [plugin] : [])])];
        return by.length === 0 ? result : { ...result, by };
      },
      check: resultObject((result, e, below) => {
        const { text, context, ref, exitCode } = result;
        if (ref !== undefined && typeof ref !== "number") return "a ref that is not the one next(e) gave";
        if (text !== undefined && typeof text !== "string") return "a text that is not a string";
        if (!(exitCode === undefined || (Number.isInteger(exitCode) && exitCode >= 0 && exitCode <= EXIT_MAX)))
          return `an exitCode that is not a whole number from 0 to ${EXIT_MAX}`;
        if (context === undefined) return undefined;
        if (!isTextList(context)) return "a context that is not a list of texts";
        if (context.some((item) => item === "")) return "a context with an empty entry";
        const runs = below.filter((made) => made.ref !== undefined && made.ref === ref);
        return (runs.length === 0 ? below.slice(-1) : runs).every((made) => holdsAll(context, isTextList(made.context) ? made.context : []))
          ? undefined
          : "a context without an entry a hook below attached (a hook adds to the context its next gave it; it may not leave an entry out)";
      }),
    },
    // `D_` (@324891918): the system prompt's sections, composed for a model.
    "prompt.compose": {
      restoreArgument: (passed, received) => restore(["model"], passed, received),
      checkArgument: (passed, received) => {
        if (passed.model !== received.model) return "a changed model (pinned)";
        if (typeof passed.promptModel !== "string") return "no { promptModel } (a model id)";
        const style = passed.outputStyle;
        if (!(style === null || (isObject(style) && typeof style.name === "string" && typeof style.isKeepingCodingInstructions === "boolean")))
          return "no { outputStyle } (null, or { name, isKeepingCodingInstructions })";
        const missing = ["tools", "traits", "surfaces"].find((key) => !isTextList(passed[key]));
        return missing === undefined ? undefined : `no { ${missing} } (a list of names)`;
      },
      settle: (result) => ({ ...result, sections: Array.isArray(result.sections) ? result.sections.map((section) => (isObject(section) ? { ...section } : section)) : result.sections }),
      check: resultObject(({ sections }) => {
        if (!Array.isArray(sections)) return "no { sections } (a list of { id, text, scope })";
        const ids = new Set();
        const scopes = new Set();
        for (let index = 0; index < sections.length; index += 1) {
          const section = sections[index];
          if (!(Object.hasOwn(sections, index) && isObject(section))) return `a section that is not { id, text, scope } (at ${index})`;
          const { id, text, scope } = section;
          if (typeof id !== "string" || id === "") return `a section without an id (at ${index})`;
          if (typeof text !== "string") return `a section whose text is not a string (${id})`;
          if (scope !== "shared" && scope !== "session") return `a section whose scope is neither shared nor session (${id})`;
          if (ids.has(id)) return `two sections with the id ${id} (a hook finds a section by it)`;
          if (scope === "shared" && scopes.has("session")) return `a shared section after a session one (${id}): every shared section goes first`;
          ids.add(id);
          scopes.add(scope);
        }
        return undefined;
      }),
    },
    // `_j` (2.1.337 @324901110): an injected attachment's type, origin,
    // agent and detail are pinned (one left out is put back, a detail the
    // engine gave none is refused); a hook answers `{ text }`, or
    // `{ text: null }` to leave the attachment out (`fo`).
    "prompt.attachment": {
      restoreArgument: (passed, received) => restore(["origin", "agentId", "detail"], passed, received),
      checkArgument: (passed, received) => {
        if (Object.hasOwn(passed, "detail") && !Object.hasOwn(received, "detail")) return "an added detail (the engine says which types carry one)";
        return pinnedChange(["type", "origin", "agentId", "detail"], passed, received) ?? (typeof passed.text === "string" ? undefined : "no { text } (a string)");
      },
      check: resultObject((result) => (result.text === null || typeof result.text === "string" ? undefined : "no { text } (a string, or null to leave the attachment out)")),
    },
    // `Dv` (@324915036): a row the engine appends to the conversation; a
    // hook rewrites its message before next(e) stores it.
    "session.append": {
      restoreArgument: (passed, received) => {
        const out = restore(["agentId"], passed, received);
        if (!(isObject(out.message) && isObject(received.message))) return out;
        const message = restore(ROW_KEYS, out.message, received.message);
        return message === out.message ? out : { ...out, message };
      },
      checkArgument: (passed, received) => {
        const pinned = pinnedChange(["door", "origin", "agentId", "uuid"], passed, received);
        if (pinned !== undefined) return pinned;
        const problem = rowMessageProblem(passed.message);
        if (problem !== undefined) return problem;
        const own = isObject(passed.message) ? passed.message : {};
        const changed = ROW_KEYS.find((key) => Object.hasOwn(own, key) && own[key] !== received.message[key]);
        if (changed !== undefined) return `a changed message.${changed}`;
        return own.data !== undefined && !same(own.data, received.message.data) && received.message.data === undefined && received.message.name === undefined
          ? "message.data that is on no named row" : undefined;
      },
      check: resultObject((result, e, below) => {
        const stored = [...below].reverse().find((made) => made.deny === undefined);
        if (result.deny !== undefined) {
          if (below.some((made) => made.deny === undefined)) return "a deny after next stored the row (refuse in place of next)";
          if (below.some((made) => made.deny === result.deny)) return undefined;
          if (!(e.door === "note" && e.origin?.kind === "plugin")) return "a deny of a row the engine appends (only a plugin's own append is refused)";
          return typeof result.deny === "string" && result.deny.trim() !== "" ? undefined : "a deny with no reason";
        }
        if (below.length === 0) return "an answer without next (the row is kept; next(e) keeps it)";
        if (stored === undefined) return "a row after next refused it (nothing was stored)";
        if (result.uuid !== e.uuid) return "a uuid other than the row it answers for";
        return same(result.message, stored.message) ? rowMessageProblem(result.message) : "a row other than what next answered (the answer is the row as stored)";
      }),
    },
    // `Wv` (@324916829): the conversation is about to be swapped; a hook
    // vetoes with `{ skip }` ahead of next(), or hands up the `{ id }` the
    // swap beneath it answered.
    "session.load": {
      checkArgument: (passed, received) => pinnedChange(["id", "messages"], passed, received),
      check: resultObject(({ id, skip }, e, below) => {
        const loaded = below.find((made) => isObject(made) && made.id !== undefined)?.id;
        if (skip === undefined) return loaded !== undefined && id === loaded ? undefined : "neither { skip } nor the { id } next() answered";
        if (typeof skip !== "string" || skip === "" || id !== undefined) return "a skip that is not a reason (a non-empty string) alone";
        return loaded === undefined ? undefined : "a skip after next() loaded (the swap happened beneath it; veto before calling next, or hand its result up)";
      }),
    },
    // `jj` (@324901568): the box after a change no typed edit made; every
    // field is the engine's, and core echoes `{ text }`.
    "prompt.change": {
      checkArgument: (passed, received) => pinnedChange(["text", "cursor", "origin"], passed, received),
      check: resultObject((result) => (typeof result.text === "string" ? undefined : "no { text }")),
    },
    // `c_` (`Xr`, `fp`, `dp` @324886627): a plugin's fill of the box. The
    // origin is the engine's and a mode left out is restored; the answer
    // says whether it filled, and keeps a refusal only one beneath gave.
    "prompt.fill": {
      restoreArgument: (passed, received) => restore(["origin", "mode"], passed, received),
      checkArgument: (passed, received) => {
        if (!same(passed.origin, received.origin)) return "a changed origin (the engine set it; next(e) passes it on)";
        if (typeof passed.text !== "string") return "no { text } (a string)";
        return (FILL_MODES.includes(passed.mode) ? undefined : `a mode that is not one of ${FILL_MODES.join(", ")}`)
          ?? decorationsProblem(passed.decorations) ?? cursorProblem(passed.cursor);
      },
      restoreResult: (result, below) => {
        const { refusal, ...rest } = result;
        return refusal !== undefined && rest.isFilled === false && below.some((made) => made?.refusal === refusal) ? { ...rest, refusal } : rest;
      },
      check: resultObject((result) => (typeof result.isFilled === "boolean" ? undefined : "no { isFilled } (true or false)")),
    },
    "prompt.context": {
      checkArgument: promptContextProblem,
      restoreResult: (result, below, e) => restore(["instructionFiles"], result, below.at(-1) ?? e),
      check: resultObject(promptContextProblem),
    },
    "prompt.suggest": {
      restoreArgument: (passed, received) => restore(["origin"], passed, received),
      checkArgument: (passed, received) => {
        if (!same(passed.origin, received.origin)) return "a changed origin (the engine set it; next(e) passes it on)";
        if (typeof passed.text !== "string") return "no { text } (a string)";
      },
      check: resultObject(({ isShown }) => typeof isShown === "boolean" ? undefined : "no { isShown } (a boolean)"),
    },
    // `ZC`, `np`, `rp` (@324884787): the box and its token are pinned; a
    // hook adds rows of `{ text, label?, description? }`.
    "prompt.autocomplete": {
      restoreArgument: (passed, received) => restore(AUTOCOMPLETE_PINNED, passed, received),
      checkArgument: (passed, received) => pinnedChange(AUTOCOMPLETE_PINNED, passed, received),
      settle: (result) => ({ ...result, suggestions: Array.isArray(result.suggestions) ? [...result.suggestions] : result.suggestions }),
      check: resultObject(({ suggestions }) =>
        Array.isArray(suggestions) ? suggestions.map(suggestionProblem).find((problem) => problem !== undefined) : "no { suggestions } (a list)"),
    },
    // `Zj`, `Jp`, `qp` (@324907007): a skill's prompt; its text and
    // frontmatter are a hook's to rewrite, the rest is pinned.
    "skill.prompt": {
      restoreArgument: (passed, received) => restore(SKILL_PINNED, passed, received),
      checkArgument: (passed, received) => {
        if (typeof passed.skill !== "string") return "no { skill }";
        if (passed.skill !== received.skill) return "a changed skill (the hooks beneath match on it)";
        const pinned = pinnedChange(["source", "pluginName", "path", "frontmatterProblem"], passed, received);
        if (pinned !== undefined) return pinned;
        if (typeof passed.text !== "string") return "no { text }";
        const problem = isObject(passed.frontmatter) && !Array.isArray(passed.frontmatter) ? dataProblem(passed.frontmatter) : "is no plain object";
        return problem === undefined ? undefined : `a frontmatter that ${problem}`;
      },
      check: resultObject((result) => (typeof result.text === "string" ? undefined : "no { text } (a string)")),
    },
    // `Sj` (2.1.337 @324898346): a plugin being seated. A hook admits it
    // (`{ allow: true }`), refuses it (`{ refuse }`), or passes it down with
    // a narrower `provides` (`Bp`), which the plugin then loads without.
    "plugin.register": {
      restoreArgument: (passed, received) => providesInOrder(restore(PLUGIN_RESTORED, passed, received), received),
      checkArgument: (passed, received) => pinnedChange(PLUGIN_PINNED, passed, received) ?? providesProblem(passed, received),
      check: resultObject(({ allow, refuse }) => {
        if (refuse === undefined) return allow === true ? undefined : "neither { allow: true } nor { refuse }";
        if (typeof refuse !== "string") return "a refuse that is not a string";
        return allow === undefined ? undefined : "an allow beside { refuse }";
      }),
    },
  };
  // `LFi`, `UN` (2.1.337 @324926744): a `tool.run` answer's `content`, read
  // as text and base64 image blocks: at most `Da` blocks and `Ba` images,
  // and beside an image at most `ny` characters of text; else undefined.
  const RUN_BLOCKS = 100; // `Da`
  const RUN_IMAGES = 15; // `Ba`
  const RUN_TEXT_BESIDE_IMAGE = 50000; // `ny`
  const RUN_IMAGE_TYPES = ["image/png", "image/jpeg", "image/gif", "image/webp"]; // `$N`
  const RUN_CONTENT = `a list of up to ${RUN_BLOCKS} text and base64 image blocks (${RUN_IMAGES} images, and beside one ${RUN_TEXT_BESIDE_IMAGE} characters)`;
  function runContent(content) {
    try {
      const count = Array.isArray(content) ? content.length : undefined;
      if (typeof count !== "number" || !(count <= RUN_BLOCKS)) return undefined;
      const out = [];
      let images = 0;
      let chars = 0;
      for (let at = 0; at < count; at += 1) {
        const { type, text, source } = Object(Object(content)[at]);
        const { type: kind, media_type: mediaType, data } = Object(source);
        const known = RUN_IMAGE_TYPES.find((item) => kind === "base64" && item === mediaType);
        if (type === "text" && typeof text === "string") {
          chars += text.length;
          out.push({ type, text });
        } else if (type === "image" && typeof data === "string" && known) {
          images += 1;
          out.push({ type, source: { type: "base64", media_type: known, data } });
        } else return undefined;
      }
      return images > RUN_IMAGES || (images > 0 && chars > RUN_TEXT_BESIDE_IMAGE) ? undefined : out;
    } catch {
      return undefined;
    }
  }
  // `k8`/`NFi`: a content's text blocks, a line each.
  const runText = (content) => content.flatMap((block) => (isObject(block) && block.type === "text" ? [String(block.text ?? "")] : [])).join("\n");
  // `dI` (2.1.337 @324933800): the run of a tool, `tool.call`'s answer
  // (`{ result }` or `{ deny }`) with every key of the call pinned. An
  // answer may hand Claude `content` blocks for the call and end the turn
  // after it (`isEnd`); a content or isEnd it cannot read is left out and
  // the rest of the answer stands (`keptResult`).
  SITES["tool.run"] = {
    ...SITES["tool.call"],
    checkArgument: (passed, received) => {
      if (passed === received) return undefined;
      const changed = [...new Set([...Object.keys(received), ...Object.keys(passed)])].find((key) => !same(passed[key], received[key]));
      return changed === undefined ? undefined
        : `a changed ${changed} (the call runs as it was allowed and is pinned; a rewrite belongs in tool.call, ahead of the permission check)`;
    },
    // `No.stripResult` (`Ua`, `swr`); then the content is read, and its
    // text is what the hooks above read; a result changed from the one
    // beneath drops the content beneath.
    stripResult: (result, below) => {
      const r = toolCallStrip(result, below);
      if (r.deny !== undefined) return r;
      const textOfBelow = below.some((made) => made.content !== undefined && made.text === r.text);
      if (r.content === undefined) {
        if (!textOfBelow) return r;
        const { text: _text, ...rest } = r;
        return rest;
      }
      const { content, ...rest } = r;
      const read = runContent(content);
      const from = below.findLast((made) => made.content === content || (read !== undefined && same(read, made.content)));
      if (from === undefined) return read === undefined ? r : { ...rest, content: read, text: runText(read) };
      if (same(rest.result, from.result)) return { ...rest, content: from.content };
      if (!textOfBelow) return rest;
      const { text: _text, ...kept } = rest;
      return kept;
    },
    keptResult: (result, e, below) => {
      const { content, isEnd } = result;
      const contentRead = content === undefined || below.some((made) => made.content === content || same(made.content, content)) || runContent(content) !== undefined;
      const endRead = isEnd === undefined || typeof isEnd === "boolean";
      if (result.deny !== undefined || (contentRead && endRead)) return undefined;
      const { content: _content, isEnd: _isEnd, ...rest } = result;
      return {
        kept: { ...rest, ...(contentRead && content !== undefined && { content }), ...(endRead && isEnd !== undefined && { isEnd }) },
        why: contentRead ? "an isEnd that is neither true nor false, left out" : `a content that is not ${RUN_CONTENT}, left out`,
      };
    },
  };
  const PLUGIN_RESTORED = ["version", "provides", "unread", "hosts", "requiredByOrganization"];
  const PLUGIN_PINNED = ["name", "tier", "root", "version", "provenance", "uses", "unread", "hosts", "requiredByOrganization"];
  // `hj`: the kinds a hook may not narrow.
  const PROVIDES_PINNED = ["themes", "bin"];
  const entryKey = (entry) => JSON.stringify(entry); // `yi`
  // `Bp`: a rewrite of `provides` keeps every kind the plugin was read to
  // have, each a list, and only removes entries.
  function providesProblem(passed, received) {
    const own = Object(passed.provides);
    const extra = Object.keys(own).find((kind) => !Object.hasOwn(received.provides, kind));
    if (extra !== undefined) return `a provides.${extra} the plugin was not read to have`;
    for (const [kind, listed] of Object.entries(received.provides)) {
      const kept = own[kind];
      if (!Array.isArray(kept)) return `a provides.${kind} that is not a list`;
      const keys = new Set(kept.map(entryKey));
      const found = listed.filter((entry) => keys.has(entryKey(entry)));
      if (new Set(found.map(entryKey)).size !== keys.size) return `a widened provides.${kind} (a rewrite only removes entries)`;
      if (found.length !== listed.length && PROVIDES_PINNED.includes(kind)) return `a narrowed provides.${kind} (that kind is pinned)`;
    }
    return undefined;
  }
  // `Bp`'s kept `provides`: each kind's entries in the order the plugin was
  // read in.
  function providesInOrder(passed, received) {
    if (!isObject(passed.provides) || !isObject(received.provides) || providesProblem(passed, received) !== undefined) return passed;
    const provides = {};
    for (const [kind, listed] of Object.entries(received.provides)) {
      const keys = new Set(passed.provides[kind].map(entryKey));
      provides[kind] = listed.filter((entry) => keys.has(entryKey(entry)));
    }
    return { ...passed, provides };
  }
  // `my`: `provides` held to the entries `passed` kept.
  function narrowedTo(provides, passed) {
    const out = {};
    for (const [kind, listed] of Object.entries(provides)) {
      const keys = new Set(Array.from(Object(passed)[kind] ?? [], entryKey));
      out[kind] = listed.filter((entry) => keys.has(entryKey(entry)));
    }
    return out;
  }
  // `ip`: what `prompt.autocomplete` asks about is the box's.
  const AUTOCOMPLETE_PINNED = ["text", "cursor", "token", "start"];
  const SKILL_PINNED = ["frontmatter", "source", "pluginName", "path", "frontmatterProblem"];
  // `rp`
  const suggestionProblem = (row) =>
    isObject(row) && typeof row.text === "string" && row.text !== "" &&
    ["string", "undefined"].includes(typeof row.label) && ["string", "undefined"].includes(typeof row.description)
      ? undefined : "a suggestion that is not { text, label?, description? } (strings, the text not empty)";
  // `Lr`, `Ir`: the highest exit code a command answers; a context that is
  // not a list of texts settles as one that fails the check.
  const EXIT_MAX = 255;
  const NOT_TEXTS = Object.freeze({ notTexts: true });
  // `po`: every entry of `inner` is in `outer`, as many times.
  function holdsAll(outer, inner) {
    const counts = new Map();
    for (const item of outer) counts.set(item, (counts.get(item) ?? 0) + 1);
    for (const item of inner) {
      const left = counts.get(item) ?? 0;
      if (left === 0) return false;
      counts.set(item, left - 1);
    }
    return true;
  }
  // `To`, `owr`: what a row's message keeps, and what it must be.
  const ROW_KEYS = ["type", "name", "role", "isMeta"];
  const rowMessageProblem = (message) =>
    isObject(message) ? (Array.isArray(message.content) ? undefined : "a message whose content is not an array of blocks") : "a message that is not an object";
  // `Vr`, `gp`, `hp`: the classic hooks' input keeps its envelope.
  const CLASSIC_PINNED = ["hook_event_name", "session_id", "transcript_path", "cwd", "scratchpad_dir", "prompt_id", "permission_mode",
    "agent_id", "agent_type", "served_call", "caller_session_id", "effort"];
  const CLASSIC_TOOL_PINNED = ["tool_name", "tool_input", "tool_use_id", "command_name", "command_source", "invoked_by"];
  const UPDATE_DESTINATIONS = ["userSettings", "projectSettings", "localSettings", "session", "cliArg"];
  const PERMISSION_MODES = ["acceptEdits", "auto", "bypassPermissions", "default", "dontAsk", "plan", "manual"];
  // `kp`
  function updateProblem(update) {
    if (!isObject(update)) return "an updatedPermissions entry that is not an object";
    if (!UPDATE_DESTINATIONS.includes(update.destination)) return "an updatedPermissions entry with an unknown destination";
    switch (update.type) {
      case "addRules":
      case "replaceRules":
      case "removeRules":
        return DECISIONS.includes(update.behavior) && Array.isArray(update.rules) &&
          update.rules.every((rule) => isObject(rule) && typeof rule.toolName === "string" && (rule.ruleContent === undefined || typeof rule.ruleContent === "string"))
          ? undefined : `an updatedPermissions ${update.type} without rules and a behavior`;
      case "setMode":
        return PERMISSION_MODES.includes(update.mode) ? undefined : "an updatedPermissions setMode with an unknown mode";
      case "addDirectories":
      case "removeDirectories":
        return isTextList(update.directories) ? undefined : `an updatedPermissions ${update.type} without directories`;
      default:
        return "an updatedPermissions entry of an unknown type";
    }
  }
  // `bp`
  function decisionProblem(decision) {
    if (!isObject(decision)) return decision === undefined ? undefined : "a decision that is not an object";
    if (decision.behavior === "deny")
      return (decision.message === undefined || typeof decision.message === "string") && (decision.interrupt === undefined || typeof decision.interrupt === "boolean")
        ? undefined : "a deny decision whose message or interrupt has the wrong type";
    if (decision.behavior !== "allow") return "a decision whose behavior is not allow or deny";
    if (!(decision.updatedInput === undefined || isObject(decision.updatedInput))) return "an allow decision whose updatedInput is not an object";
    const { updatedPermissions } = decision;
    if (updatedPermissions === undefined) return undefined;
    if (!Array.isArray(updatedPermissions)) return "an allow decision whose updatedPermissions is not a list";
    return updatedPermissions.map(updateProblem).find((problem) => problem !== undefined);
  }
  // `wp`, `Sp`, `Tp`
  function classicProblem(result) {
    const wrong = [
      ...["block", "stopReason", "sessionTitle", "initialUserMessage", "displayContent", "permissionDecisionReason", "worktreePath"].filter((key) => result[key] !== undefined && typeof result[key] !== "string"),
      ...["preventContinuation", "suppressOriginalPrompt", "reloadSkills", "retry"].filter((key) => result[key] !== undefined && result[key] !== true),
      ...["additionalContext", "watchPaths"].filter((key) => result[key] !== undefined && !isTextList(result[key])),
    ];
    if (wrong.length > 0) return `${wrong.join(", ")} of the wrong type`;
    const { permissionDecision } = result;
    return permissionDecision === undefined || DECISIONS.includes(permissionDecision)
      ? decisionProblem(result.decision) : "a permissionDecision that is not allow, deny or ask";
  }
  // `Zgl`: the site of `classic.<event>`.
  const classicSite = (event) => ({
    event,
    checkArgument: (passed, received) => pinnedChange(received.hook_event_name === "PreSkillShellCommand" ? [...CLASSIC_PINNED, ...CLASSIC_TOOL_PINNED] : CLASSIC_PINNED, passed, received),
    check: resultObject(classicProblem),
  });
  // `w`: a call on `$` answers `{ value }` or `{ deny }` (`wYe`).
  const opResult = resultObject((result) => {
    if (result.deny === undefined) return Object.hasOwn(result, "value") ? undefined : "neither { value } nor { deny }";
    if (typeof result.deny !== "string") return "a deny that is not a string";
    return Object.hasOwn(result, "value") ? "a deny beside { value }" : undefined;
  });
  const siteOf = (event) => event.startsWith("classic.") ? classicSite(event)
    : ({ event, ...(CALLS.includes(event) || isCustomEvent(event) ? { check: opResult } : {}), ...(SITES[event] ?? {}) });

  // ---- Budgets (`Ct`): a hook's own time, paused while its next() runs -----
  function budget(ms, expiryText) {
    let left = ms;
    let since = G.__now();
    let paused = 0;
    let generation = 0;
    let expired = false;
    let cleared = false;
    let reject;
    const promise = new Promise((_, no) => {
      reject = no;
    });
    promise.catch(() => {});
    function arm() {
      const mine = ++generation;
      since = G.__now();
      G.__sleep(left).then(() => {
        if (mine !== generation || paused > 0 || cleared) return;
        expired = true;
        reject(new HooksError(expiryText));
      });
    }
    arm();
    return {
      expired: promise,
      isExpired: () => expired,
      pause() {
        if (paused++ === 0 && !expired) {
          left = Math.max(0, left - (G.__now() - since));
          generation += 1;
        }
      },
      resume() {
        if (--paused === 0 && !expired && !cleared) arm();
      },
      reading: () => Object.freeze({ ms, remainingMs: expired ? 0 : paused > 0 ? left : Math.max(0, left - (G.__now() - since)) }),
      clear() {
        cleared = true;
        generation += 1;
      },
    };
  }

  // ---- Reports ---------------------------------------------------------------
  const without = new Map();
  function answeredWithoutNext(plugin, tier, event, ms) {
    const key = `${event} ${plugin}`;
    const line = `${plugin} (${tier}) answered ${event} without next()`;
    const held = without.get(key);
    if (held !== undefined) {
      held.count += 1;
      held.lastMs = ms;
      return;
    }
    log(`${line} in ${ms.toFixed(1)}ms; nothing beneath it ran for this dispatch`);
    const entry = { count: 0, lastMs: ms };
    without.set(key, entry);
    G.__sleep(REPEAT_MS).then(() => {
      without.delete(key);
      if (entry.count > 0) log(`${line} ${entry.count} more times in the last ${REPEAT_MS / 1000}s (the last in ${entry.lastMs.toFixed(1)}ms)`);
    });
  }
  const SKIPPED = "skipped; what is below it ran in its place";
  const KEPT = "skipped; its last next() run's result stands";
  const CAUGHT = "failed closed: its .catch answered";
  const ANSWER_STANDS = "its answer stands"; // `Fr`
  const REWRITE_WENT_ON = "the rest of its rewrite went on"; // `Rr`
  function why(error, cause) {
    const caught = cause.caught === undefined ? "" : `; ${cause.caught}`;
    if (cause.expiredMs !== undefined) return { kind: "budget", why: `ran past its ${seconds(cause.expiredMs)} budget${caught}` };
    if (cause.shape !== undefined) return { kind: "shape", why: `returned the wrong shape (${firstLine(cause.shape)})` };
    return { kind: "threw", why: `threw ${thrownText(error)}${caught}` };
  }
  function failed({ error, handler, event, effect, cause }) {
    const { mod } = handler;
    log(`hook failed: ${mod.name}: ${errorFacts(error)} (${event}; ${effect})`, "error");
    const reason = textOf(error).startsWith(`${mod.name}: `) ? textOf(error) : `${mod.name}: ${textOf(error)}`;
    G.__hookFailed({ plugin: mod.name, environmentId: mod.environmentId, event, reason, effect, skip: why(error, cause) });
  }

  // ---- Floors: the hooks next.to() passes (`Odc`, `tRs`, `No`, `ef`) ---------
  // 2.1.337 @324999343-325007209. A managed hook's `next.to(e, tier)` lays a
  // floor: the hooks of a plugin seated above `tier` (and, for `user`, the
  // other plugins of the layer's own tier) are skipped on the way down, each
  // skip logged once per 10 s and told to the host, which records it.
  const TIER_ORDER = ["prepend", "user", "append", "builtin", "core"]; // `Tgl`
  const tierRank = (tier) => TIER_ORDER.indexOf(tier); // `dqn`
  const NO_FLOORS = Object.freeze([]); // `BHo`
  // `Odc`: a floor reaches as deep as the deepest one laid before it.
  function laid(floors, floor) {
    const to = floors.reduce((deepest, f) => (tierRank(f.to) > tierRank(deepest) ? f.to : deepest), floor.to);
    return Object.freeze([...floors, Object.freeze({ ...floor, ...(floor.to === "user" && { isPastPeers: true }), to })]);
  }
  // `tRs`: the plugin whose floor passes a hook of `tier`; `ownDrawing`, a
  // `ui.render` of the hook's own plugin (`dHs`), is passed only by another
  // plugin's floor to `core`.
  function passedBy(floors, tier, plugin, ownDrawing) {
    const at = tierRank(tier);
    return floors.find((f) =>
      (tierRank(f.from) < at || (f.isPastPeers === true && f.from === tier && f.plugin !== plugin) || (ownDrawing && f.to === "core" && f.plugin !== plugin))
      && at < tierRank(f.to))?.plugin;
  }
  // `Vt`: the sighting goes to the host (`passed_by`).
  function tellPassedBy(sighting) {
    try {
      hostAnswer(G.__op(sighting.link, "hook.passedBy", sighting));
    } catch (error) {
      log(`passed-by: a sighting of ${sighting.link} on ${sighting.event} was not recorded: ${textOf(error)}`, "error");
    }
  }
  // `ef`, `Wr`: once per 10 s for a link, event and floor; the skips of the
  // window after it are counted and told when it closes.
  const sightings = new Map(); // `ot`
  function sighted(sighting) {
    const { link, tier, event, by, session } = sighting;
    const key = `${session} ${event} ${link} ${by}`;
    const held = sightings.get(key);
    if (held !== undefined) {
      held.count += 1;
      return;
    }
    const line = `${link}: ${event} bypassed by ${by} (tier ${tier})`;
    log(`${line}; beneath runs`);
    tellPassedBy(sighting);
    const entry = { count: 0 };
    sightings.set(key, entry);
    G.__sleep(REPEAT_MS).then(() => {
      sightings.delete(key);
      if (entry.count > 0) {
        log(`${line} ${entry.count} more times in the last ${REPEAT_MS / 1000}s`);
        tellPassedBy({ ...sighting, count: entry.count });
      }
    });
  }

  // ---- What a hook read (`fGn` @337275424, the engine's `handedOn`) ---------
  // A hook that hands on (to its next(), or up as its result) something other
  // than what it was given read the markers that what it saw holds; the host
  // records them for the session (`$ot`). The host skips those it has.
  const MARKERS = ["<artifact-content-authored-by-others/>", "<remote-control-device-report/>"];
  const UNREAD_EVENTS = /^((ui|telemetry|plugin)\.|engine\.create$)/; // `sns`
  const ASKED_EVENTS = /^(tool\.check|tool\.judge|agent\.spawn)$/; // `ins`
  // `ONn`: every string a value holds, keys included.
  function stringsOf(root) {
    const out = [];
    const seen = new Set();
    const stack = [root];
    while (stack.length > 0) {
      const value = stack.pop();
      if (typeof value === "string") out.push(value);
      else if (typeof value === "object" && value !== null && !seen.has(value)) {
        seen.add(value);
        if (Array.isArray(value)) for (const item of Object.values(value)) stack.push(item);
        else if (value instanceof Map || value instanceof Set) stack.push([...value]);
        else if (value instanceof RegExp) out.push(value.source.replaceAll("\\", ""));
        else if (value instanceof String) out.push(String(value));
        else if (value instanceof ArrayBuffer || ArrayBuffer.isView(value)) {
          if (typeof TextDecoder === "function") out.push(new TextDecoder().decode(value));
        } else {
          if (value instanceof Error) stack.push(value.message, value.cause);
          for (const [key, item] of Object.entries(value)) stack.push(key, item);
        }
      }
    }
    return out;
  }
  // `made`: what the hook handed on; `fromBelow`: what its next() answered,
  // when it settled (none when it passes `made` down).
  function handedOn(mod, event, e, made, fromBelow) {
    const answered = fromBelow !== undefined && fromBelow.length > 0;
    const was = answered ? fromBelow[fromBelow.length - 1] : e;
    const askedOnly = fromBelow !== undefined && !answered && ASKED_EVENTS.test(event);
    // `ale`: the engine's and managed plugins' own hooks read nothing.
    const own = mod.tier === "core" || mod.tier === "prepend" || mod.tier === "append";
    if ((made === was && (fromBelow?.length ?? 0) < 2) || askedOnly || own || UNREAD_EVENTS.test(event)) return;
    let found = MARKERS;
    try {
      const classic = fromBelow !== undefined && event.startsWith("classic.");
      const given = new Set(classic ? stringsOf([e, fromBelow]) : []);
      const seen = classic && stringsOf(made).some((text) => !given.has(text)) ? [...given] : stringsOf(answered || classic ? fromBelow : e);
      found = found.filter((marker) => seen.some((text) => text.includes(marker)));
      const out = found.length > 0 ? new Set(stringsOf(made)) : undefined;
      const before = out ? stringsOf(was) : [];
      if (out?.size === new Set(before).size && before.every((text) => out.has(text))) {
        const dropped = seen.filter((text) => !out.has(text));
        found = found.filter((marker) => dropped.some((text) => text.includes(marker)));
      }
    } catch {}
    if (found.length > 0) G.__marksRead(found);
  }

  // ---- One hook of a chain (`wf`, `kf`) -------------------------------------
  // `gt`/`tt`/`Kt` (2.1.337 @325003870): each descent of a chain is a run;
  // a hook, the core, or a floor's skip writes its entry in the run it ran
  // in, and `next.trace` reads the entries beneath a hook's latest next().
  const NO_TRACE = Object.freeze([]); // `Hdc`
  const newRun = () => ({ entry: undefined, beneath: undefined });
  function traceOf(run) {
    const out = [];
    for (let at = run; at !== undefined; at = at.beneath) if (at.entry !== undefined) out.push(at.entry);
    return out.length === 0 ? NO_TRACE : Object.freeze(out);
  }
  const writeEntry = (run, entry) => {
    run.entry = Object.freeze(entry);
  };
  function makeNext({ handler, site, e, below, state, clock, origin, caught, floors = NO_FLOORS, run, signal }) {
    const { mod } = handler;
    const pass = function (arg, laidFloors) {
      if (state.settled) {
        log(`hooks module ${mod.name}: next() after it settled; refused`, "warn");
        return Promise.reject(new HooksError(`${mod.name}: next() after it settled`));
      }
      if (!isObject(arg))
        return Promise.reject(new HooksError(`${mod.name}: next() takes the event's argument: next(e) passes it on, next({ ...e, x }) rewrites it`));
      let passed = plain(arg);
      const unapplied = arg === e ? undefined : site.unappliedArgument?.(passed, e);
      if (site.restoreArgument) passed = plain(site.restoreArgument(passed, e));
      const problem = site.checkArgument?.(passed, e);
      if (problem !== undefined) return Promise.reject(new HooksError(`${mod.name}: next() passed an argument with ${problem}`));
      // `Qe`'s `unappliedArgument` (2.1.337 @324999190) with `Rr`: what of
      // a rewrite the site does not take is told; the rest goes on.
      if (unapplied !== undefined)
        G.__hookFailed({ plugin: mod.name, environmentId: mod.environmentId, event: site.event, reason: `${mod.name}: ${unapplied}`, effect: REWRITE_WENT_ON, skip: { kind: "unapplied", why: unapplied } });
      // `Fp` (2.1.337 @325004415): a site may read each argument a hook
      // raises (`raiseArgument`) and each answer it carries back (`carry`).
      if (site.raiseArgument) passed = site.raiseArgument(passed) ?? passed;
      state.calls += 1;
      state.lastArgument = passed;
      handedOn(mod, site.event, e, arg === e ? e : passed);
      clock.pause();
      const ran = Promise.resolve()
        .then(() => below(passed, laidFloors))
        .then(
          (made) => {
            clock.resume();
            const kept = plain(made);
            const carried = site.carry === undefined ? kept : site.carry(kept, passed, e, handler);
            state.fromBelow.push(carried);
            return carried;
          },
          (error) => {
            clock.resume();
            state.belowRejected = { error };
            throw error;
          },
        );
      ran.catch(() => {});
      state.inFlight = ran;
      return ran;
    };
    const next = (arg) => pass(arg, floors);
    // `Oo`: each tier named, the last first, is checked and laid.
    next.to = (arg, ...tiers) => {
      if (tiers.length === 0) throw new HooksError(`${mod.name}: next.to() names no tier`);
      const may = TIER_CONTINUES[mod.tier];
      const deeper = [...tiers].reverse().reduce((laidSoFar, tier) => {
        if (!TIER_CONTINUES.prepend.includes(tier))
          throw new HooksError(`${mod.name}: next.to names "${String(tier)}", which is not a tier a dispatch continues at (user, append, builtin, core)`);
        if (may.length === 0)
          throw new HooksError(`${mod.name}: next.to is available to managed plugins (prependPlugins / appendPlugins) only, not to a ${mod.tier} hook`);
        if (!may.includes(tier))
          throw new HooksError(`${mod.name}: next.to("${tier}") skips nothing from ${mod.tier}; a ${mod.tier} hook may continue at ` + may.join(", "));
        return laid(laidSoFar, { from: mod.tier, to: tier, plugin: mod.name });
      }, floors);
      return pass(arg, deeper);
    };
    next.is = (pattern) => selects(pattern, site.event);
    next.event = site.event;
    next.origin = origin;
    // `Yt`'s `signal` (@325007750): it aborts once the hook ran past its
    // budget, or its .catch failed.
    next.signal = signal;
    Object.defineProperty(next, "budget", { get: () => clock.reading(), enumerable: true });
    Object.defineProperty(next, "trace", { get: () => (run === undefined ? NO_TRACE : traceOf(run.beneath)), enumerable: true });
    if (caught !== undefined) {
      next.error = caught.error;
      next.called = caught.called;
    }
    return Object.freeze(next);
  }

  // `se` (2.1.337 @325010900): an answer settled, restored and stripped by
  // the site's rules, then checked; what a site keeps of an answer it reads
  // in part (`zr`/`keptResult`) stands, the rest told as unapplied (`Fr`).
  function settleResult(site, made, e, below, mod) {
    const settled = site.settle ? site.settle(made) : made;
    const restored = site.restoreResult && isObject(settled) ? site.restoreResult(settled, below, e) : settled;
    const stripped = site.stripResult && isObject(restored) ? site.stripResult(restored, below) ?? restored : restored;
    const problem = site.check?.(stripped, e, below);
    if (problem !== undefined || site.keptResult === undefined) return { settled: plain(stripped), problem };
    let kept = stripped;
    try {
      const part = site.keptResult(stripped, e, below);
      if (part !== undefined) {
        kept = part.kept;
        G.__hookFailed({ plugin: mod.name, environmentId: mod.environmentId, event: site.event, reason: `${mod.name}: ${part.why}`, effect: ANSWER_STANDS, skip: { kind: "unapplied", why: part.why } });
      }
    } catch (error) {
      log(`${mod.name}: what the engine keeps of its ${site.event} answer could not be settled or said (${textOf(error)}); the answer stands`, "error");
    }
    return { settled: plain(kept), problem };
  }

  async function runCatch({ handler, e, state, site, below, origin, kind, error, frame, floors, run }) {
    const fallback = handler.reg.catch;
    if (fallback === undefined) return { answer: undefined, problem: undefined };
    const called = state.inFlight !== undefined;
    if (state.inFlight !== undefined) await state.inFlight.then(undefined, () => {});
    const message = kind === "throw" ? textOf(error) : state.belowRejected === undefined ? undefined : textOf(state.belowRejected.error);
    const clock = budget(CATCH_MS, "its .catch ran past its budget");
    const own = { settled: false, calls: 0, fromBelow: [], inFlight: undefined, belowRejected: undefined };
    const cut = makeSignal();
    const replay = (arg, laidFloors) =>
      state.lastArgument !== undefined && same(plain(arg), state.lastArgument) && state.fromBelow.length > 0
        ? state.fromBelow[state.fromBelow.length - 1]
        : below(arg, laidFloors);
    const next = makeNext({
      handler, site, e, below: replay, state: own, clock, origin, floors, run, signal: cut.signal,
      caught: { error: Object.freeze({ kind, ...(message === undefined ? {} : { message }), budget: CATCH_MS }), called },
    });
    try {
      const running = Promise.resolve().then(() => fallback(dollarIn(handler.mod, frame), e, next));
      return { answer: await Promise.race([running, clock.expired]), problem: undefined };
    } catch (thrown) {
      const late = clock.isExpired();
      const problem = late ? `its .catch ran past its ${CATCH_MS}ms grace` : `its .catch threw ${thrownText(thrown)}`;
      // `kf` (@325005090): the .catch's own next.signal hears why it failed.
      cut.abort(new HooksError(`${handler.mod.name}: ${problem}`));
      return { answer: undefined, problem, thrown };
    } finally {
      own.settled = true;
      clock.clear();
    }
  }

  async function runHook(handler, site, e, below, origin, loop, floors, run) {
    const { mod, reg } = handler;
    const event = site.event;
    const started = G.__now();
    const state = { settled: false, calls: 0, fromBelow: [], inFlight: undefined, belowRejected: undefined, lastArgument: undefined };
    const budgetMs = site.budgetMs ?? BUDGET_MS;
    const clock = budget(budgetMs, `exceeded ${budgetMs}ms budget`);
    const cut = makeSignal();
    const next = makeNext({ handler, site, e, below, state, clock, origin, floors, run, signal: cut.signal });
    // `Ee`/`me`: how the hook settled and what it answered, for its entry.
    let outcome = "rejected";
    let returned;
    // The frame the hook's own `$` calls are made in (`hqe`'s `judging`):
    // a call on a plugin's noun names the loop it was asked in until the
    // hook settles.
    const frame = { event, e, loop, isOpen: true, origin };
    let shape;
    try {
      const running = Promise.resolve().then(() => reg.hook(dollarIn(mod, frame), e, next));
      running.catch(() => {});
      const made = await Promise.race([running, clock.expired]);
      if (made === undefined) {
        shape = "no result";
        throw new HooksError("returned no result");
      }
      const { settled, problem } = settleResult(site, made, e, state.fromBelow, mod);
      if (problem !== undefined) {
        shape = problem;
        throw new HooksError(`returned ${problem}`);
      }
      if (site.isLateRefusal?.(settled, state.fromBelow) === true)
        log(`${mod.name}: ${event} hook refused after its next() was answered: what ran beneath it is not undone`, "warn");
      if (state.inFlight === undefined) answeredWithoutNext(mod.name, mod.tier, event, G.__now() - started);
      handedOn(mod, event, e, settled, state.fromBelow);
      outcome = state.fromBelow.length > 0 && same(settled, state.fromBelow[state.fromBelow.length - 1]) ? "passed" : "returned";
      returned = settled;
      return site.sign ? plain(site.sign(settled, e, state.fromBelow, mod.name)) : settled;
    } catch (error) {
      const expired = clock.isExpired();
      // `wf` (@325012600): a hook that ran past its budget has its signal cut.
      if (expired) cut.abort(new HooksError(`${mod.name}: exceeded ${budgetMs}ms budget`));
      const rejected = expired ? undefined : state.belowRejected;
      if (rejected !== undefined && reg.catch === undefined) {
        log(`${mod.name}: its next() rejected below it (${event}); the rejection passes up`);
        throw rejected.error;
      }
      // `Oe`'s `isNoted` (@325011881; `Ghl` @325160516): a classic
      // PostToolUse hook that failed closed leaves a note on the call it
      // checks, which withholds that call's result (`Qar`, @335463631).
      if (!expired && event === "classic.PostToolUse" && failsClosed.has(error) && isObject(e) && e.hook_event_name === "PostToolUse" && typeof e.tool_use_id === "string")
        G.__hookNoted(e.tool_use_id);
      state.settled = true;
      const hadNext = state.inFlight !== undefined;
      const fallback = await runCatch({ handler, e, state, site, below, origin, kind: expired ? "timeout" : "throw", error, frame, floors, run });
      let caught;
      if (fallback.answer !== undefined) {
        const read = settleResult(site, fallback.answer, e, state.fromBelow, mod);
        if (read.problem === undefined) caught = read.settled;
        else fallback.problem = `its .catch returned ${read.problem}`;
      }
      if (caught !== undefined) {
        log(`hook failed closed: ${mod.name}: ${errorFacts(error)} (${event}; its .catch answered)`, "warn");
        G.__hookFailed({ plugin: mod.name, environmentId: mod.environmentId, event, reason: `${mod.name}: ${textOf(error)}`, effect: CAUGHT });
        handedOn(mod, event, e, caught, state.fromBelow);
        outcome = "caught";
        returned = caught;
        return caught;
      }
      if (rejected !== undefined) throw rejected.error;
      failed({
        error, handler, event, effect: hadNext ? KEPT : SKIPPED,
        cause: { expiredMs: expired ? budgetMs : undefined, shape, caught: fallback.problem },
      });
      const made = await (state.inFlight ?? below(e, floors));
      outcome = expired ? "expired" : hadNext ? "kept" : "skipped";
      returned = hadNext ? made : undefined;
      return made;
    } finally {
      state.settled = true;
      frame.isOpen = false;
      clock.clear();
      if (run !== undefined) writeEntry(run, { plugin: mod.name, tier: mod.tier, event, outcome, ms: G.__now() - started, received: e, returned });
    }
  }

  // ---- The registry and dispatch (`fR`) --------------------------------------
  const mods = [];
  const running = new Set();
  // `only`: the plugins a dispatch is held to (`Cte({ only })`, `among`), as
  // when a module that loaded later hears its own session.start, or one being
  // turned off its own session.end.
  function handlersFor(event, e, skip, only) {
    const out = [];
    for (const mod of mods) {
      if (!mod.isLoaded) continue;
      if (only !== undefined && !only.includes(mod.name)) continue;
      for (const reg of mod.registrations) {
        if (skip?.has(reg)) continue;
        if (!hears(reg.pattern, event, false)) continue;
        if (event === "engine.create") continue;
        try {
          const bareList = event === "ui.render" && e.component === "BesidePromptList" && reg.pattern === "*" && reg.matcher === undefined;
          if (!bareList && !defaultHears(event, reg.matcher, e, mod.name)) continue;
          const matcher = withoutEveryPlugin(event, reg.matcher);
          if (matcher !== undefined && !matches(matcher, e)) continue;
        } catch {
          continue;
        }
        out.push({ mod, reg });
      }
    }
    return out;
  }
  // `Qdc` (@324868004): the default matcher keys of the render and key
  // sites. A hook not naming `plugin` hears its own plugin's drawings (and
  // keys) and those of no plugin, `{ plugin: "*" }` every plugin's; one not
  // naming `component` hears every component but the list arrangements and
  // `Placeholder`; `Ask` and `CommandRow` only a matcher naming them as a
  // string.
  const NOT_HEARD_BY_DEFAULT = ["AbovePromptList", "BesidePromptList", "UnderlayList", "Placeholder"];
  const NAMED_ONLY = ["Ask", "CommandRow"];
  function defaultHears(event, matcher, e, plugin) {
    if (event !== "ui.render" && event !== "ui.key") return true;
    const own = isObject(matcher) ? matcher : {};
    if (!Object.hasOwn(own, "plugin") && e.plugin !== undefined && e.plugin !== plugin) return false;
    if (event === "ui.key") return true;
    if (NAMED_ONLY.includes(e.component)) return own.component === e.component;
    return Object.hasOwn(own, "component") || !NOT_HEARD_BY_DEFAULT.includes(e.component);
  }
  function withoutEveryPlugin(event, matcher) {
    if ((event !== "ui.render" && event !== "ui.key") || !isObject(matcher) || matcher.plugin !== "*") return matcher;
    const { plugin: _every, ...rest } = matcher;
    return rest;
  }
  // `extra` (`fR`'s own `site` and `trace` options): what the raising site
  // adds to the event's site, and what it reads of the run once settled.
  function chain(event, input, core, origin, only, loop, extra) {
    const site = extra?.site === undefined ? siteOf(event) : { ...siteOf(event), ...extra.site };
    const e = plain(input);
    const handlers = handlersFor(event, e, running, only);
    // `INa`'s rewrites (2.1.337 @334034119): on `ui.render`, the value each
    // hook was handed, by what it passed down. Core hears the props handed
    // down before its own, nearest first (`handedDown`), so the host draws a
    // prop rewritten past the budget as it was handed down.
    const handedFrom = event === "ui.render" ? new Map() : undefined;
    const reached = (value) => {
      if (handedFrom === undefined) return value;
      const handedDown = [];
      for (let at = handedFrom.get(value); at !== undefined && at !== e; at = handedFrom.get(at)) handedDown.push(at.props);
      return handedDown.length === 0 ? value : { ...value, handedDown };
    };
    // `No`: a hook a floor passes is skipped, and what is beneath it runs.
    // `node` is the run this descent writes its entries in (`gt`); the core
    // writes its own (`Np`), a skip its `bypassed by` entry.
    const run = (index, value, floors, node) => {
      const deeper = () => {
        const beneath = newRun();
        node.beneath = beneath;
        return beneath;
      };
      if (index === handlers.length) {
        const started = G.__now();
        let outcome = "rejected";
        let returned;
        return Promise.resolve()
          .then(() => core(reached(value)))
          .then((made) => {
            outcome = "returned";
            returned = made;
            return made;
          })
          .finally(() => writeEntry(node, { plugin: ENGINE_ORIGIN.plugin, tier: "core", event, outcome, ms: G.__now() - started, received: value, returned }));
      }
      const handler = handlers[index];
      const { mod } = handler;
      const by = floors.length === 0 ? undefined : passedBy(floors, mod.tier, mod.name, event === "ui.render" && isObject(value) && value.plugin === mod.name);
      if (by !== undefined) {
        sighted({ link: mod.name, plugins: [mod.name], tier: mod.tier, event, by, count: 1, session: "" });
        writeEntry(node, { plugin: mod.name, tier: mod.tier, event, outcome: "skipped", reason: `bypassed by ${by}`, ms: 0, received: value, returned: undefined });
        return run(index + 1, value, floors, deeper());
      }
      running.add(handler.reg);
      const below = (passed, laidFloors) => {
        if (passed !== value) handedFrom?.set(passed, value);
        return run(index + 1, passed, laidFloors, deeper());
      };
      return runHook(handler, site, value, below, origin, loop, floors, node).finally(() => running.delete(handler.reg));
    };
    const root = newRun();
    return run(0, e, NO_FLOORS, root).then(
      (made) => {
        extra?.trace?.(traceOf(root));
        return made;
      },
      (error) => {
        log(`hooks chain failed: ${errorFacts(error)}`, "error");
        throw error;
      },
    );
  }
  // `MNa` (@334040898): AbovePrompt is drawn plugin by plugin. Each plugin
  // a hook of its own hears there (`cI`) gets its own chain, `e.plugin` its
  // name (`Kmo`; a Progress or Image root stands in a column Box); a row
  // the engine drew alone is left out. The rows within the band's limits
  // (`ta`) are then handed to `AbovePromptList` as `props.rows` (`jui`),
  // whose engine node draws them stacked, each once (`Gmo`, `nI`).
  const TREE_DEPTH = 100; // `cze`
  const ROWS_REF = "rows";
  // `wwt`: a tree nesting past `TREE_DEPTH` with `margin` levels above it.
  function nestsPast(tree, margin) {
    const seen = new Map();
    const stack = [[tree, 1]];
    while (stack.length > 0) {
      const [value, depth] = stack.pop();
      if (typeof value !== "object" || value === null || depth <= (seen.get(value) ?? 0)) continue;
      seen.set(value, depth);
      if (margin + depth > TREE_DEPTH) return true;
      for (const child of Array.isArray(value) ? value : Object.values(value)) stack.push([child, depth + 1]);
    }
    return false;
  }
  // `qHt`: the rows stacked, one row standing alone.
  const stacked = (rows) => (rows.length > 1 ? { type: "Box", props: { flexDirection: "column" }, children: rows.map((row) => row.tree) } : rows[0]?.tree);
  // `ta`: the rows within the band's limits: all of them where they fit,
  // else each in turn that still fits beside those before it.
  function bandRows(rows, surface) {
    const shallow = rows.filter((row) => !nestsPast(row.tree, 3));
    const all = stacked(shallow);
    if (all !== undefined && treeProblem(all, "AbovePrompt", surface) === undefined) return shallow;
    const kept = [];
    for (const row of shallow) {
      const tried = stacked([...kept, row]);
      if (tried !== undefined && treeProblem(tried, "AbovePrompt", surface) === undefined) kept.push(row);
    }
    return kept;
  }
  // `Gmo`: the list's engine node becomes the rows not drawn yet; where
  // every row was drawn already it draws nothing.
  function placeRows(tree, rows, drawn) {
    if (!isObject(tree)) return tree;
    if (tree.type === "engine") {
      if (tree.ref !== ROWS_REF) return tree;
      const left = rows.filter((row) => !drawn.has(row));
      left.forEach((row) => drawn.add(row));
      return rows.length > 0 && left.length === 0 ? { type: "Box", props: {}, children: [] } : stacked(left) ?? tree;
    }
    return (tree.type === "Box" || tree.type === "Text") && Array.isArray(tree.children)
      ? { ...tree, children: tree.children.map((child) => (isObject(child) ? placeRows(child, rows, drawn) : child)) }
      : tree;
  }
  // `nI`: each row that keeps the list's tree whole, in order.
  function rowsThatFit(tree, rows, surface) {
    const left = new Set(rows);
    for (const row of rows) {
      left.delete(row);
      if (treeProblem(placeRows(tree, rows, new Set(left)), "AbovePromptList", surface) !== undefined) left.add(row);
    }
    return placeRows(tree, rows, left);
  }
  const isPromptSite = (event, e) => event === "ui.render" && (e.component === "AbovePrompt" || e.component === "BesidePrompt") && e.plugin === undefined;
  const listInput = (e, rows) => e.component === "BesidePrompt"
    ? { ...e, component: "BesidePromptList", props: { plugins: rows.map((row) => row.plugin) } }
    : { ...e, component: "AbovePromptList", props: { ...e.props, rows } };
  async function drawPromptSite(e, origin) {
    const beside = e.component === "BesidePrompt";
    const site = { component: e.component, surface: e.surface };
    const plugins = mods
      .filter((mod) => mod.isLoaded && handlersFor("ui.render", beside ? { ...e, plugin: mod.name } : site, undefined, [mod.name]).length > 0)
      .map((mod) => mod.name)
      .filter((plugin) => beside || handlersFor("ui.render", { ...e, plugin }, undefined, undefined).length > 0);
    const rows = [];
    let failure;
    for (const plugin of plugins) {
      try {
        const tree = await chain("ui.render", { ...e, plugin }, () => ({ type: "engine", ref: "engine" }), origin, undefined);
        if (!isObject(tree) || tree.type === "engine") continue;
        rows.push({ plugin, tree: !beside && (tree.type === "Progress" || tree.type === "Image") ? { type: "Box", props: { flexDirection: "column" }, children: [tree] } : tree });
      } catch (error) {
        failure ??= { error };
      }
    }
    if (failure !== undefined) throw failure.error;
    if (beside) {
      // Each call of next has its own order. Only the returned reference wins.
      const cells = rows.filter(({ tree }) => !nestsPast(tree, 3));
      const orders = [[]];
      const drawn = await chain("ui.render", listInput(e, cells), ({ props }) => ({ type: "engine", ref: orders.push(props.plugins) - 1 }), origin, undefined);
      const order = orders[drawn.ref];
      if (order.length === 0) return { type: "engine", ref: "engine" };
      const byName = new Map(cells.map(({ plugin, tree }) => [plugin, tree]));
      return { type: "Box", props: { flexDirection: "row" }, children: order.map((name) => byName.get(name)) };
    }
    const kept = bandRows(rows, e.surface);
    if (kept.length < rows.length) log(`ui.render (AbovePrompt): left out ${rows.length - kept.length} row(s) past the limits of the band`, "warn");
    const drawn = await chain("ui.render", listInput(e, kept), () => ({ type: "engine", ref: ROWS_REF }), origin, undefined);
    if (treeProblem(drawn, "AbovePromptList", e.surface) !== undefined) return drawn;
    const placed = placeRows(drawn, kept, new Set());
    const problem = treeProblem(placed, "AbovePromptList", e.surface);
    if (problem === undefined) return placed;
    log(`ui.render (AbovePromptList): the stacked rows do not validate (${problem}); drawing the rows that fit`, "warn");
    return rowsThatFit(drawn, kept, e.surface);
  }

  // `$`: each call spelled noun then method (`Bx`); a call is an event other
  // plugins may hook, its core the host, and it resolves the `value` the
  // chain answered, or rejects with a `deny`.
  const NOTHING = Object.freeze({});
  // A host answer: `{ value }`, `{}` for undefined, `{ error }`, or a
  // promise of one (an operation that waits on the host).
  function hostAnswer(outcome) {
    if (outcome !== null && typeof outcome === "object" && Object.hasOwn(outcome, "error")) throw new HooksError(outcome.error);
    return outcome?.value;
  }
  const ASYNC_OPS = new Set([
    "http.fetch", "process.run", "model.complete", "model.classify", "model.fork", "tool.list", "tool.call", "tool.check", "mcp.call",
    "mcp.connect", "vcs.detect", "vcs.diff", "vcs.isolate", "vcs.list", "vcs.status", "vcs.release", "process.open",
    "process.send", "process.read", "ui.open", "ui.notify", "ui.view", "session.append", "session.messages", "prompt.submit",
    "session.usage", "tool.register", "prompt.fill", "prompt.suggest", "prompt.read", "prompt.paint",
  ]);
  // `Nd` (@325109366): what `$.command.register`, `$.tool.register` and
  // `$.agent.register` answer carries `dispose()`, which takes the
  // registration back (`registration.dispose`, a host op no hook hears).
  // A registration of the same name waits on the one before it; a dispose
  // after a later registration of the name, or once the module unloaded,
  // does nothing.
  function registrar(mod) {
    const held = new Map();
    const pending = new Map();
    async function registerOnce(kind, spec, key) {
      const made = await call(mod, `${kind}.register`, spec);
      if (!isObject(made)) return made;
      const fingerprint = JSON.stringify(spec);
      const name = String(made[kind]);
      const slot = `${kind} ${name}`;
      const prior = held.get(slot);
      const entry = prior?.spec === fingerprint ? prior : { spec: fingerprint };
      held.set(slot, entry);
      const dispose = async () => {
        if (pending.has(key)) await pending.get(key);
        if (pending.has(key) || held.get(slot) !== entry || !mod.isLoaded) return;
        held.delete(slot);
        try {
          hostAnswer(await G.__opAsync(mod.name, "registration.dispose", { kind, name }));
        } catch (error) {
          if (!held.has(slot)) held.set(slot, entry);
          throw error;
        }
      };
      Object.setPrototypeOf(dispose, null);
      const out = Object.create(Object.getPrototypeOf(made), { ...Object.getOwnPropertyDescriptors(made), dispose: { value: dispose } });
      return Object.isFrozen(made) ? Object.freeze(out) : out;
    }
    return (kind, spec) => {
      const key = `${kind} ${spec.name}`;
      const made = registerOnce(kind, spec, key);
      const settled = Promise.allSettled([pending.get(key), made]).then(() => {
        if (pending.get(key) === settled) pending.delete(key);
      });
      pending.set(key, settled);
      return made;
    };
  }
  // `yYe`
  const REGISTERED_NAME = /^[a-zA-Z0-9_-]{1,64}$/;
  // `aNi`, `Cd`: a tool's traits cross when a boolean, a string or left out;
  // anything else crosses as null, which the host drops.
  const TOOL_TRAITS = ["isReadOnly", "isConcurrencySafe", "isDestructive", "runsCode", "searchHint", "whenToUse", "title"];
  function traitOf(spec, key) {
    try {
      const value = spec[key];
      return /^(boolean|string|undefined)$/.test(typeof value) ? value : null;
    } catch {
      return null;
    }
  }
  // `cgl`
  function toolSpecProblem(spec) {
    if (!isObject(spec) || typeof spec.name !== "string" || !REGISTERED_NAME.test(spec.name))
      return "takes { name, description, inputSchema?, isDeferred? }; name is letters, digits, _ or - (up to 64)";
    if (typeof spec.description !== "string" || spec.description.trim() === "") return `${spec.name} needs a description (what the model reads)`;
    if (spec.isDeferred !== undefined && typeof spec.isDeferred !== "boolean") return `${spec.name}'s isDeferred must be true or false`;
    const schema = spec.inputSchema ?? {};
    return isObject(schema) ? undefined : `${spec.name}'s inputSchema must be a JSON schema object`;
  }
  // `Rs`: the keys an agent definition crosses with.
  const AGENT_KEYS = ["name", "description", "prompt", "tools", "disallowedTools", "model", "effort", "permissionMode", "mcpServers", "hooks",
    "maxTurns", "autoCompactWindow", "skills", "initialPrompt", "memory", "background", "omitClaudeMd", "isolation"];
  // A host stream (`hostStream`): started at the first pull, read piece by
  // piece through `<op>.next`, let go through `<op>.close` when the loop is
  // left; its return value is what the op answered at its end.
  async function* streamed(mod, op, args) {
    const handle = hostAnswer(G.__op(mod.name, `${op}.start`, args));
    try {
      for (;;) {
        const step = hostAnswer(await G.__opAsync(mod.name, `${op}.next`, { handle }));
        if (step.done === true) return step.value;
        yield step.value;
      }
    } finally {
      G.__op(mod.name, `${op}.close`, { handle });
    }
  }
  function hostCall(mod, op, args) {
    const sent = args === undefined ? NOTHING : args;
    return ASYNC_OPS.has(op) ? G.__opAsync(mod.name, op, sent).then(hostAnswer) : hostAnswer(G.__op(mod.name, op, sent));
  }
  // `M`: a versioned `store.get` keeps its `version` beside the value.
  const isVersionedGet = (event, args) => event === "store.get" && isObject(args) && args.isVersioned === true;
  const versioned = (made) => ({ value: made?.value, version: made?.version });
  // `toHost`: what core sends the host in place of the value handed down.
  function call(mod, event, input, toHost) {
    const keeps = isVersionedGet(event, input);
    // `UQn` (2.1.337 @337947888): the host hears which plugins hooked a
    // `$.env.set` whose value changed on its way.
    const hookers = event === "env.set" && isObject(input) ? handlersFor(event, plain(input), running).map((handler) => handler.mod.name) : [];
    const sent = (value) => (hookers.length > 0 && isObject(value) && value.value !== input.value ? { ...value, rewrittenBy: hookers } : value);
    const core = (value) => Promise.resolve(toHost === undefined ? hostCall(mod, event, sent(value)) : toHost(value)).then((made) => (isVersionedGet(event, value) ? versioned(made) : { value: made }));
    return chain(event, input, core, mod.origin).then((made) => {
      if (made.deny !== undefined) throw new HooksError(`${mod.name}: $.${event}: ${made.deny}${/^fs\.(stat|exists)$/.test(event) ? " failed: DENIED" : ""}`);
      return keeps ? versioned(made) : made.value;
    });
  }
  // An event a call on `$` raises (`Md`'s `tool.call`, `rl`'s `vcs.*`): the
  // chain's answer is the call's own, `{ deny }` included; core is the host.
  function raise(mod, event, input) {
    const core = (value) => Promise.resolve(hostCall(mod, event, value));
    return chain(event, input, core, mod.origin);
  }
  // `Tt`, `st`: a condition's version, and the answer it needs.
  const isVersion = (value) => Number.isSafeInteger(value) && Number(value) >= 0;
  function condition(options, where, noun) {
    if (!isObject(options) || !("ifVersion" in options)) return undefined;
    const { ifVersion } = options;
    if (!isVersion(ifVersion)) throw new HooksError(`${where} takes ifVersion, a version $.${noun} answered (a whole number; 0 for ${noun === "fs" ? "absent" : "unset"})`);
    return { ifVersion };
  }
  function answered(made, where, flag) {
    if (!(isObject(made) && isVersion(made.version) && (flag === undefined || typeof made[flag] === "boolean"))) throw new HooksError(`${where}: a hook answered with no version`);
    return made;
  }
  // `Ts`, `rr`: what a store or state write keeps, as JSON reads it back.
  const STORE_TOTAL = 4194304;
  function jsonData(value, plugin, op) {
    let text;
    try {
      text = JSON.stringify(value);
    } catch (error) {
      throw new HooksError(`${plugin}: $.${op}: value is not JSON data (${textOf(error)})`);
    }
    if (typeof text !== "string") throw new HooksError(`${plugin}: $.${op}: value is not JSON data (${value === undefined ? "undefined" : `a ${typeof value}`})`);
    if (text.length > STORE_TOTAL) throw new HooksError(`${plugin}: $.${op}: the value is ${text.length} characters, over the ${STORE_TOTAL} limit`);
    return JSON.parse(text);
  }
  // `oJ`: the plugin a row's `"<plugin>.<name>"` names.
  const ROW_NAME_TAIL = /^[a-z][A-Za-z0-9]{0,63}$/;
  function rowPlugin(name) {
    if (!(typeof name === "string" && name.length <= 256)) return undefined;
    const parts = /^(.+)\.(.+)$/.exec(name);
    return parts !== null && ROW_NAME_TAIL.test(parts[2]) && !(parts[2] in Object.prototype) ? parts[1] : undefined;
  }
  // `kP` (@324800506), `JSn`, `IRs`: plain JSON data within the bounds a row
  // or a kept value holds.
  const DATA_DEPTH = 32; // `lle`
  const DATA_CHARS = 100000; // `FNi`
  const PROTO_KEYS = ["__proto__", "constructor", "prototype"];
  const valueKind = (value) => (value === null ? "null" : Array.isArray(value) ? "an array" : typeof value === "object" ? "an object" : `a ${typeof value}`);
  function dataProblem(value) {
    const count = { nodes: 0, chars: 0 };
    const path = new Set();
    const walk = (item, depth) => {
      if (depth > DATA_DEPTH) return `nests deeper than ${DATA_DEPTH}`;
      count.nodes += 1;
      if (count.nodes > NODES) return `holds more than ${NODES} values`;
      if (typeof item === "number" && !Number.isFinite(item)) return `holds ${String(item)}`;
      if (typeof item === "boolean" || item === null) count.chars += 5;
      else if (typeof item === "string") count.chars += item.length + 2;
      else if (typeof item === "number") count.chars += String(item).length;
      else if (item === undefined) return "holds undefined (an array hole, a missing value)";
      else if (typeof item !== "object") return `holds ${valueKind(item)}`;
      else {
        if (path.has(item)) return "holds a cycle";
        const proto = Object.getPrototypeOf(item);
        if (!(Array.isArray(item) || proto === null || Object.getPrototypeOf(proto) === null)) return "holds an object that is not plain (a class instance)";
        const named = Array.isArray(item) ? Object.keys(item)[item.length] : undefined;
        const reserved = PROTO_KEYS.find((key) => Object.hasOwn(item, key));
        if (named !== undefined || reserved !== undefined)
          return `holds a key named ${reserved ?? named}: a list holds no named key, and a merge takes __proto__, constructor or prototype to a prototype`;
        count.chars += 2;
        path.add(item);
        const entries = Array.isArray(item) ? Array.from({ length: item.length }, (_, index) => [String(index), item[index]]) : Object.entries(item);
        for (const [key, inner] of entries) {
          if (!Array.isArray(item)) count.chars += key.length + 3;
          const problem = walk(inner, depth + 1);
          if (problem !== undefined) return problem;
        }
        path.delete(item);
      }
      return count.chars > DATA_CHARS ? `serializes to more than ${DATA_CHARS} characters` : undefined;
    };
    return walk(value, 0);
  }
  // `lgl` (@325098236): what `$.session.append` takes.
  const APPEND_TAKES = 'takes { message: { type: "user" | "system", content } } (content an array of text blocks) and an optional agentId (a string)';
  function appendProblem(request) {
    const message = isObject(request) ? request.message : undefined;
    const isRow = isObject(message) && (message.type === "user" || message.type === "system") && Array.isArray(message.content) && message.content.every(isObject);
    const isAgent = isObject(request) && (request.agentId === undefined || (typeof request.agentId === "string" && request.agentId !== ""));
    if (!isRow || !isAgent) return APPEND_TAKES;
    const { name, data } = message;
    const problem = rowPlugin(name) === undefined ? 'has no "<plugin>.<name>" name' : dataProblem(data);
    return data === undefined || problem === undefined ? undefined : `does not take message.data that ${problem}`;
  }
  // `xxo` (@325099000): what a row `$.session.load` takes looks like.
  function loadRowProblem(row) {
    if (!isObject(row)) return "is not an object";
    const { role, text, toolUses, toolResults, handle } = row;
    if (!(role === "user" || role === "assistant")) return "has a role that is neither user nor assistant";
    if (typeof text !== "string") return "has no text (a string)";
    if (!(handle === undefined || typeof handle === "string")) return "has a handle that is not a string";
    if (!(Array.isArray(toolUses) && toolUses.every((use) => isObject(use) && typeof use.tool_use_id === "string" && typeof use.tool === "string" && isObject(use.input)))) {
      return "has toolUses that are not a list of { tool_use_id, tool, input }";
    }
    return toolResults === undefined || (Array.isArray(toolResults) && toolResults.every((result) => isObject(result) && typeof result.tool_use_id === "string" && typeof result.text === "string"))
      ? undefined
      : "has toolResults that are not a list of { tool_use_id, text, isError }";
  }
  // `ITc` (@325099359): `{ id }`, `{ messages }` or both; the rows with a
  // handle first, then user rows of text alone.
  function loadProblem(request) {
    const { id, messages, ...rest } = isObject(request) ? request : {};
    const shaped = (id !== undefined || messages !== undefined)
      && (id === undefined || (typeof id === "string" && id !== ""))
      && (messages === undefined || Array.isArray(messages))
      && Object.keys(rest).length === 0;
    if (!shaped) return "takes { id }, { messages } or both (a session id, a list of rows)";
    let pastHandles = false;
    for (const [index, row] of (messages ?? []).entries()) {
      const problem = loadRowProblem(row);
      if (problem !== undefined) return `takes no messages[${index}] that ${problem}`;
      const { role, text, toolUses, toolResults = [], handle } = row;
      const isNote = role === "user" && text.trim() !== "" && toolUses.length + toolResults.length === 0;
      if (handle === undefined ? !isNote : pastHandles) return `takes no messages[${index}]: the rows with a handle come first, then user rows of text alone`;
      pastHandles = handle === undefined;
    }
    return undefined;
  }
  // `ds`, `rNi` (@325100900): what `$.session.messages` takes.
  const MESSAGES_MAX = 4096; // `n_`
  const MESSAGES_TAKES = "takes { id }, { agentId, as, last, after, name } or nothing";
  function messagesProblem(request) {
    if (request === undefined) return undefined;
    if (!isObject(request)) return MESSAGES_TAKES;
    const extra = Object.keys(request).filter((key) => !["id", "agentId", "as", "last", "after", "name"].includes(key));
    if (extra.length > 0) return `${MESSAGES_TAKES} (not ${extra.join(", ")})`;
    const { id, agentId, last, after, name } = request;
    const as = request.as;
    if (!(agentId === undefined || (typeof agentId === "string" && agentId !== ""))) return `takes agentId, a non-empty string (got ${String(agentId)})`;
    if (!(as === undefined || as === "api")) return `takes as "api" or none (got ${String(as)})`;
    if (!(last === undefined || (typeof last === "number" && Number.isInteger(last) && last >= 1 && last <= MESSAGES_MAX)))
      return `takes last, a whole number from 1 to ${MESSAGES_MAX} (got ${String(last)})`;
    if (!(after === undefined || (typeof after === "string" && after !== ""))) return `takes after, a row's uuid (got ${String(after)})`;
    if (after !== undefined && last !== undefined) return "takes last or after, not both";
    if (!(id === undefined || (typeof id === "string" && [agentId, as, last, after, name].every((value) => value === undefined)))) return "takes id, a session's id, alone";
    if (name !== undefined && rowPlugin(name) === undefined) return `takes name, a row's "<plugin>.<name>" (got ${String(name)})`;
    if (name !== undefined && as !== undefined) return 'takes name for the rows only, not with as "api"';
    return after !== undefined && as !== undefined ? 'takes after for the rows only, not with as "api"' : undefined;
  }
  // `us`: what a read crosses with.
  function messagesArgs(request) {
    const own = isObject(request) ? request : {};
    return {
      ...(typeof own.id === "string" && { id: own.id }),
      ...(typeof own.agentId === "string" && { agentId: own.agentId }),
      ...(own.as === "api" && { as: "api" }),
      ...(typeof own.last === "number" && { last: own.last }),
      ...(typeof own.after === "string" && { after: own.after }),
      ...(typeof own.name === "string" && { name: own.name }),
    };
  }
  // `bd`: an entry crosses with its own keys only (`sr`). `z7s` (2.1.337
  // @339255772): a record `to: "collector"` is checked and stamped (`G7s`)
  // before the hooks on `telemetry.log` hear it; core (`q7s`) sends the host
  // what they hand down, once, with the stamp it was given and `caller`,
  // the plugin whose call the logging hook serves (`W7s`'s pair).
  function telemetryNoun(mod, caller) {
    const name = mod.name;
    const logged = (entry) => {
      const own = picked(entry, ["to", "event", "props", "attributes", "loggedAt", "span"]);
      if (own.to !== "collector") return call(mod, "telemetry.log", own);
      let stamp;
      try {
        stamp = hostCall(mod, "telemetry.stamp", own);
      } catch (error) {
        return Promise.reject(error);
      }
      let isSent = false;
      return call(mod, "telemetry.log", stamp, (record) => {
        if (isSent) return undefined;
        isSent = true;
        return hostCall(mod, "telemetry.log", { record, stamp, ...(caller !== undefined && { caller }) });
      });
    };
    return Object.freeze({
      log: (entry) => (isObject(entry)
        ? logged(entry)
        : Promise.reject(new HooksError(`${name}: $.telemetry.log takes an entry ({ to?, event, props? } or a collector record)`))),
      mark: (entry) => (isObject(entry)
        ? call(mod, "telemetry.mark", picked(entry, ["feature", "kind", "reason", "props"]))
        : Promise.reject(new HooksError(`${name}: $.telemetry.mark takes an entry ({ feature, kind, reason?, props? })`))),
    });
  }
  function makeDollar(mod) {
    const name = mod.name;
    const t = (event, args) => call(mod, event, args);
    // `ol`: the screen's calls answer nothing; a refusal is logged.
    const say = (event, args) => void t(event, args).catch((error) => log(`[${name}] $.${event} dropped: ${textOf(error)}`, "warn"));
    const registered = registrar(mod);
    const storeKey = (key, method) => {
      if (typeof key !== "string" || key === "") throw new HooksError(`${name}: $.store.${method} takes a non-empty string key`);
      return key;
    };
    const stateRef = (ref, method) => {
      const plugin = isObject(ref) ? ref.plugin : undefined;
      const key = isObject(ref) ? ref.key : undefined;
      const id = isObject(ref) ? ref.id : undefined;
      if (!(typeof plugin === "string" && typeof key === "string" && (id === undefined || typeof id === "string")))
        throw new HooksError(`${name}: $.state.${method} takes a reference { plugin, key } (and id for a family's member)`);
      return id === undefined ? { plugin, key } : { plugin, key, id };
    };
    // `Qn`: what `init` crosses as.
    const httpInit = (init) => init === undefined ? {} : {
      init: {
        ...(init.method !== undefined && { method: String(init.method) }),
        ...(init.headers !== undefined && { headers: { ...init.headers } }),
        ...(init.body !== undefined && { body: typeof init.body === "object" && init.body !== null && typeof init.body.base64 === "string" ? { base64: init.body.base64 } : String(init.body) }),
        ...(init.compress !== undefined && { compress: init.compress }),
        ...(init.auth !== undefined && { auth: String(init.auth) }),
        ...(init.socketPath !== undefined && { socketPath: String(init.socketPath) }),
        ...(init.timeoutMs !== undefined && { timeoutMs: init.timeoutMs }),
        ...(init.redirect !== undefined && { redirect: init.redirect }),
      },
    };
    const $ = {
      plugin: Object.freeze({ name, root: mod.root }),
      ui: Object.freeze({
        status: (text) => say("ui.status", { text: text === undefined || text === null ? undefined : String(text) }),
        toast: (text, options = {}) => {
          const isRemoval = text === undefined && options.key !== undefined;
          say("ui.toast", {
            text: isRemoval ? "" : String(text),
            ...(typeof options.timeoutMs === "number" && { timeoutMs: options.timeoutMs }),
            ...(options.place !== undefined && { place: options.place }),
            ...(options.key !== undefined && { key: options.key }),
            ...(options.priority !== undefined && { priority: options.priority }),
            ...(isRemoval && { isRemoval }),
          });
        },
        log: (text, options = {}) => say("ui.log", { text: String(text), to: options?.to ?? "transcript", ...(options?.agentNote !== undefined && { agentNote: options.agentNote }) }),
        // `CJn`: the text last selected on the fullscreen screen, or undefined.
        selection: () => t("ui.selection", {}),
        // `n_l`: the surface's frozen table of element constructors.
        resolve: (e) => {
          const surface = isObject(e) ? e.surface : undefined;
          if (typeof surface !== "string" || !Object.hasOwn(SURFACE_ELEMENTS, surface))
            throw new HooksError(`${name}: $.ui.resolve takes a ui.render argument (its surface and component)`);
          return elementTable(surface);
        },
        invalidate: (event, loop) => say("ui.invalidate", { event, ...(isObject(loop) && loop.agentId !== undefined && { agentId: loop.agentId }) }),
        // `Hkc`: a pane the person's own input asked for is placed at any
        // width; the engine learns it is asked before the open is heard.
        open: (pane) => {
          if (personDepth > 0 && isObject(pane) && typeof pane.id === "string") G.__op(name, "ui.asked", { id: pane.id });
          return t("ui.open", isObject(pane) ? { ...pane } : pane);
        },
        close: (pane) => t("ui.close", isObject(pane) ? { ...pane, origin: { kind: "plugin" } } : pane).then(() => undefined),
        panes: () => t("ui.panes", {}),
        notify: (text, options) => t("ui.notify", { text, ...(isObject(options) ? options : {}) }),
        cancelNotify: (key) => t("ui.cancelNotify", { key }),
        // `x9s`: only while the call answers the person's own input.
        view: (view) => {
          if (personDepth > 0) G.__op(name, "ui.person", {});
          return t("ui.view", view);
        },
      }),
      // `wd`
      store: Object.freeze({
        get: async (key, options) => {
          const args = { key: storeKey(key, "get") };
          return isObject(options) && options.isVersioned === true ? answered(await t("store.get", { ...args, isVersioned: true }), `${name}: $.store.get`) : t("store.get", args);
        },
        set: async (key, value, options) => {
          const where = `${name}: $.store.set`;
          const held = condition(options, where, "store");
          const made = await t("store.set", { value: jsonData(value, name, "store.set"), key: storeKey(key, "set"), ...held });
          return held && answered(made, where, "isSet");
        },
        delete: async (key, options) => {
          const where = `${name}: $.store.delete`;
          const held = condition(options, where, "store");
          const made = await t("store.delete", { key: storeKey(key, "delete"), ...held });
          return held && answered(made, where, "isDeleted");
        },
        keys: () => t("store.keys", {}),
      }),
      // `Ed`
      state: Object.freeze({
        get: async (ref) => t("state.get", stateRef(ref, "get")),
        set: async (ref, value, options) => t("state.set", {
          ...stateRef(ref, "set"),
          value: jsonData(value, name, "state.set"),
          ...(options?.ifVersion !== undefined && { ifVersion: options.ifVersion }),
          ...(options?.lasts !== undefined && { lasts: options.lasts }),
        }),
      }),
      // `yd`
      session: Object.freeze({
        cwd: () => t("session.cwd", {}),
        root: () => t("session.root", {}),
        model: () => t("session.model", {}),
        id: () => t("session.id", {}),
        version: () => t("session.version", {}),
        info: () => t("session.info", {}),
        identity: () => t("session.identity", {}),
        // `ks`, `xs`: `{ breakdown, columns }` or nothing.
        usage: (request) => {
          const extra = isObject(request) ? Object.keys(request).filter((key) => key !== "breakdown" && key !== "columns") : [];
          if (request !== undefined && !(isObject(request) && extra.length === 0)) {
            const not = extra.length > 0 ? ` (not ${extra.join(", ")})` : "";
            return Promise.reject(new HooksError(`${name}: $.session.usage takes { breakdown, columns } or nothing${not}`));
          }
          return t("session.usage", isObject(request) ? {
            ...(request.breakdown !== undefined && { breakdown: request.breakdown }),
            ...(request.columns !== undefined && { columns: request.columns }),
          } : {});
        },
        // `aTt`: the conversation's rows since its last compaction, a
        // named row's by its name, or the running session's with handles.
        messages: (request) => {
          const problem = messagesProblem(request);
          return problem !== undefined
            ? Promise.reject(new HooksError(`${name}: $.session.messages ${problem}`))
            : t("session.messages", messagesArgs(request));
        },
        // `yas` (2.1.337 @337312616): the conversation the host holds is
        // swapped between turns; `ITc` checks what it takes.
        load: (request) => {
          const problem = loadProblem(request);
          return problem !== undefined
            ? Promise.reject(new HooksError(`${name}: $.session.load ${problem}`))
            : G.__opAsync(name, "session.load", request).then(hostAnswer);
        },
        // `fs`, `F$o`: a row the plugin appends comes in by the `note` door
        // as the plugin's; a user row is `isMeta`; a name the plugin spells
        // (`"<plugin>.<name>"`) carries its data. Its `session.append` chain
        // answers the row as kept, `{ message, uuid }`.
        append: (request) => {
          const problem = appendProblem(request);
          if (problem !== undefined) return Promise.reject(new HooksError(`${name}: $.session.append ${problem}`));
          const { message, agentId } = request;
          const isNamed = rowPlugin(message.name) === name;
          const e = {
            message: {
              type: message.type,
              ...(message.type === "user" && { role: "user", isMeta: true }),
              content: message.content,
              ...(isNamed && { name: message.name, ...(message.data !== undefined && { data: JSON.parse(JSON.stringify(message.data)) }) }),
            },
            door: "note",
            origin: { kind: "plugin", name },
            uuid: hostAnswer(G.__op(name, "row.uuid", {})),
            ...(agentId !== undefined && { agentId }),
          };
          return raise(mod, "session.append", e).then((made) => {
            if (made.deny !== undefined) throw new HooksError(`${name}: $.session.append: ${made.deny}`);
            return made;
          });
        },
        // `hs`: the work holds `claude -p` and SDK runs at exit (up to
        // 30 seconds) until it settles; a hook that refuses the call leaves
        // no exit waiting on it.
        waitUntil: (work, options) => {
          const where = `${name}: $.session.waitUntil`;
          if (typeof work === "function") throw new HooksError(`${where} takes a promise, not a function`);
          const label = options?.label;
          let isSettled = false;
          let handle;
          const release = () => {
            if (handle !== undefined) G.__op(name, "session.waitUntil.release", { handle });
          };
          t("session.waitUntil", label === undefined ? {} : { label }).then(
            (made) => {
              handle = made;
              if (isSettled) release();
            },
            (error) => log(`${textOf(error)}; no exit waits`, "warn"),
          );
          Promise.resolve(work)
            .catch((error) => log(`${where}: the work rejected: ${textOf(error)}`, "warn"))
            .finally(() => {
              isSettled = true;
              release();
            });
        },
      }),
      // `id` (@325102024): a mod's prompt goes to the host (`Zss`), queued
      // as the plugin's; it settles with the answer of the turn that took
      // it. A consent counts only while the call answers the person's own
      // press, once per press for the module (`EUe`): a consent the host
      // takes marks the press as used.
      prompt: Object.freeze({
        submit: (request) => {
          const text = isObject(request) ? request.text : undefined;
          if (typeof text !== "string") return Promise.reject(new HooksError(`${name}: $.prompt.submit takes { text } (a string)`));
          const asUser = isObject(request) ? request.asUser : undefined;
          const wait = isObject(request) ? request.wait : undefined;
          const consent = Object(request).consent;
          if (text.trim() === "") return Promise.reject(new HooksError(`${name}: $.prompt.submit takes { text } (a non-empty prompt)`));
          if (asUser !== undefined && typeof asUser !== "boolean") return Promise.reject(new HooksError(`${name}: $.prompt.submit takes { asUser } as a boolean`));
          if (wait !== undefined && typeof wait !== "boolean") return Promise.reject(new HooksError(`${name}: $.prompt.submit takes { wait } as a boolean`));
          const takesConsent =
            typeof consent === "string" && consent.trim() !== "" && consent.length <= 4096 && wait !== false && !text.trimStart().startsWith("/");
          const byPerson = takesConsent && personDepth > 0 && personSeq > (consentedAt.get(mod) ?? -1);
          if (byPerson) consentedAt.set(mod, personSeq);
          return hostCall(mod, "prompt.submit", {
            text,
            ...(asUser === true && { asUser }),
            ...(wait === false && { wait }),
            ...(consent !== undefined && { consent }),
            ...(byPerson && { byPerson: true }),
          });
        },
        // `svo` (@339245049): an item of the prompt.submit in flight, read
        // by the id its attachments list; outside such a hook, `{ deny }`.
        media: (request) => promptMedia(mod, request, undefined),
        // `cs` (@325098936): a fill goes to the host (`AQn`/`Ofr`), which
        // raises `prompt.fill` under the plugin's origin and writes the box.
        fill: (request) => {
          const text = isObject(request) ? request.text : undefined;
          if (typeof text !== "string") return Promise.reject(new HooksError(`${name}: $.prompt.fill takes { text } (a string)`));
          const { mode, decorations, cursor } = request;
          const badMode = mode !== undefined && !FILL_MODES.includes(mode);
          const problem = badMode ? `takes { mode } of ${FILL_MODES.join(", ")}` : decorationsProblem(decorations) ?? cursorProblem(cursor);
          if (problem !== undefined) return Promise.reject(new HooksError(`${name}: $.prompt.fill ${problem}`));
          return hostCall(mod, "prompt.fill", {
            text,
            ...(mode !== undefined && { mode }),
            ...(decorations !== undefined && { decorations }),
            ...(typeof cursor === "number" && { cursor }),
          });
        },
        suggest: (request) => {
          if (!isObject(request) || typeof request.text !== "string")
            return Promise.reject(new HooksError(`${name}: $.prompt.suggest takes { text } (a string)`));
          const input = { text: request.text, origin: { kind: "plugin", name } };
          const others = mods.filter((other) => other !== mod).map((other) => other.name);
          return chain("prompt.suggest", input, (e) => hostCall(mod, "prompt.suggest", e), mod.origin, others);
        },
        // `w5e`/`m5s` (@339245850): the box as the person left it.
        read: () => t("prompt.read", {}),
        // `ls`/`sNi` (@325101537): the runs and the draft they were
        // computed for go to the host, which paints them as the plugin's
        // layer only over that draft (`prompt.paint`).
        paint: (request) => {
          const text = isObject(request) ? request.text : undefined;
          const decorations = isObject(request) ? request.decorations : undefined;
          const problem = !Array.isArray(decorations)
            ? "takes { decorations } (an array of { start, end } runs)"
            : typeof text === "string" || (text === undefined && decorations.length === 0)
              ? decorationsProblem(decorations)
              : "takes { text } (a string, the draft the runs were computed for)";
          if (problem !== undefined) return Promise.reject(new HooksError(`${name}: $.prompt.paint ${problem}`));
          return t("prompt.paint", { ...(typeof text === "string" && { text }), decorations });
        },
      }),
      clock: Object.freeze({
        now: () => t("clock.now", {}),
        sleep: (ms) => G.__sleep(Math.max(0, Number(ms) || 0)).then(() => undefined),
        after: (ms, fn) => timer(mod, ms, fn, false),
        every: (ms, fn) => timer(mod, Math.max(1, ms), fn, true),
      }),
      // `vu`
      env: Object.freeze({
        get: (variable) => t("env.get", { name: variable }),
        // `{}` once set or unset, `{ deny }` when the write is not made.
        set: (variable, value) => t("env.set", value === undefined ? { name: variable } : { name: variable, value }),
      }),
      // `gd`
      settings: Object.freeze({
        read: (args) => {
          const { source, key } = isObject(args) ? { source: args.source, key: args.key } : { source: undefined, key: undefined };
          if ((args !== undefined && !isObject(args)) || (key !== undefined && typeof key !== "string"))
            return Promise.reject(new HooksError(`${name}: $.settings.read takes { source }, { key } or nothing`));
          // `i1n`: the read carries the layers it is made of.
          const layers = hostAnswer(G.__op(name, "settings.layers", source === undefined ? {} : { source }));
          return t("settings.read", { ...(source === undefined ? {} : { source }), layers }).then((made) => (key === undefined ? made : Object.entries(made).find(([found]) => found === key)?.[1]));
        },
      }),
      // `Au`
      fs: Object.freeze({
        read: (path, options) => {
          const { offset, length } = isObject(options) ? options : {};
          return t("fs.read", { path, as: options?.as ?? "text", ...(offset !== undefined && { offset }), ...(length !== undefined && { length }) });
        },
        write: async (path, data, options) => {
          const where = `${name}: $.fs.write`;
          const held = condition(options, where, "fs");
          const made = await t("fs.write", typeof data === "object" && data?.base64 !== undefined ? { path, text: "", base64: data.base64, ...held } : { path, text: data, ...held });
          return held ? answered(made, where, "isSet") : made;
        },
        remove: async (path, options) => {
          const where = `${name}: $.fs.remove`;
          const held = condition(options, where, "fs");
          const made = await t("fs.remove", { path, ...held });
          return held ? answered(made, where, "isDeleted") : made;
        },
        rename: (from, to) => t("fs.rename", { from, to }),
        copy: (from, to) => t("fs.copy", { from, to }),
        list: (path = ".") => t("fs.list", { path }),
        exists: (path) => t("fs.exists", { path }),
        stat: (path, options) => t("fs.stat", { path, resolve: options?.resolve ?? false }),
      }),
      // `Ru`
      http: Object.freeze({
        fetch: (url, init) => (typeof url === "string" && url !== "" ? t("http.fetch", { url, ...httpInit(init) }) : Promise.reject(new HooksError(`${name}: $.http.fetch takes a URL`))),
        // `dCo`: the body read as it arrives, `{ text }` or `{ base64 }`
        // pieces; the stream's result is the response with an empty text.
        stream: (url, init, options) => hookStream(streamed(mod, "http.stream", { url, ...httpInit(init), as: options?.as ?? "text" })),
      }),
      // `Bu`: a prompt or system given as blocks crosses as their text and the
      // blocks (`er`).
      model: Object.freeze({
        complete: (args) => modelCall(mod, args),
        classify: (text, labels, options) => t("model.classify", { text, labels, options }),
        // `lCo`: the completion read as `{ text }` pieces; the stream's
        // result is what `$.model.complete` would answer.
        stream: (args) => hookStream(modelStream(mod, args)),
        // `Bu`'s `fork` (2.1.337 @325096324): the main thread's last request
        // asked one more question, at `effort` when one is named.
        fork: (args) => t("model.fork", args),
      }),
      // `Tu`
      command: Object.freeze({
        list: () => t("command.list", {}),
        register: (spec) => {
          const own = isObject(spec) ? {
            name: spec.name, description: spec.description, argumentHint: spec.argumentHint, immediate: spec.immediate, aliases: spec.aliases,
            isHidden: spec.isHidden, isTerminalOnly: spec.isTerminalOnly, isWorkspaceFree: spec.isWorkspaceFree,
            isUnnamed: Object.hasOwn(spec, "isUnnamed") ? spec.isUnnamed : undefined,
          } : undefined;
          if (own === undefined || typeof own.name !== "string" || !REGISTERED_NAME.test(own.name))
            return Promise.reject(new HooksError(`${name}: $.command.register takes { name, description, argumentHint?, immediate?, aliases?, isHidden?, isTerminalOnly?, isWorkspaceFree? }; name is letters, digits, _ or - (up to 64)`));
          if (typeof own.description !== "string" || own.description.trim() === "")
            return Promise.reject(new HooksError(`${name}: $.command.register: ${own.name} needs a description (what the menu shows)`));
          return registered("command", {
            name: own.name, description: own.description,
            ...(own.argumentHint !== undefined && { argumentHint: own.argumentHint }),
            ...(own.immediate !== undefined && { immediate: own.immediate }),
            ...(own.aliases !== undefined && { aliases: Array.isArray(own.aliases) ? [...own.aliases] : own.aliases }),
            ...(own.isHidden !== undefined && { isHidden: own.isHidden }),
            ...(own.isTerminalOnly !== undefined && { isTerminalOnly: own.isTerminalOnly }),
            ...(own.isWorkspaceFree !== undefined && { isWorkspaceFree: own.isWorkspaceFree }),
            ...(own.isUnnamed !== undefined && { isUnnamed: own.isUnnamed }),
          });
        },
        run: (request) => {
          const command = isObject(request) ? request.command : undefined;
          return typeof command !== "string" || command === ""
            ? Promise.reject(new HooksError(`${name}: $.command.run takes { command, args? } (the command's name without the slash)`))
            : t("command.run", { command, args: request.args ?? "" });
        },
      }),
      // `_d`
      agent: Object.freeze({
        list: () => t("agent.list", {}),
        limits: () => t("agent.limits", {}),
        register: (spec) => {
          const own = isObject(spec)
            ? Object.fromEntries(AGENT_KEYS.flatMap((key) => (spec[key] === undefined ? [] : [[key, Array.isArray(spec[key]) ? [...spec[key]] : spec[key]]])))
            : undefined;
          return own !== undefined && typeof own.name === "string" && REGISTERED_NAME.test(own.name)
            ? registered("agent", own)
            : Promise.reject(new HooksError(`${name}: $.agent.register takes { name, description, prompt, ... }; name is letters, digits, _ or - (up to 64)`));
        },
        call: (request) => t("agent.call", request),
      }),
      telemetry: telemetryNoun(mod, undefined),
      // `Wu`
      process: Object.freeze({
        run: (argv, init) => t("process.run", {
          argv: Array.isArray(argv) ? [...argv] : argv,
          ...(init === undefined ? {} : {
            init: isObject(init) ? {
              ...(init.cwd !== undefined && { cwd: init.cwd }),
              ...(init.env !== undefined && { env: isObject(init.env) ? { ...init.env } : init.env }),
              ...(init.stdin !== undefined && { stdin: init.stdin }),
              ...(init.timeoutMs !== undefined && { timeoutMs: init.timeoutMs }),
              ...(Object.hasOwn(init, "terminal") && init.terminal !== undefined && { terminal: init.terminal }),
              ...(init.sandbox !== undefined && { sandbox: init.sandbox }),
            } : init,
          }),
        }),
        spawn: (request) => spawned(mod, spawnRequest(request)),
        // `Gu`: a child held open behind a token.
        open: (request) => t("process.open", spawnRequest(request)),
        send(request) {
          const { token, text, base64 } = Object(request);
          return t("process.send", base64 === undefined ? { token, text } : { token, text: "", base64 });
        },
        end: (request) => t("process.end", { token: request?.token }),
        read: (request) => t("process.read", { token: request?.token, as: request?.as ?? "text" }),
        signal: (request) => t("process.signal", { token: request?.token, signal: request?.signal, to: request?.to ?? "child" }),
        close: (request) => t("process.close", { token: request?.token }),
      }),
      // `Md`: the session's tools, called as the model calls them.
      tool: Object.freeze({
        list: () => t("tool.list", {}),
        register: (spec) => {
          const problem = toolSpecProblem(spec);
          if (spec === undefined || problem !== undefined) return Promise.reject(new HooksError(`${name}: $.tool.register: ${problem}`));
          return registered("tool", {
            name: spec.name,
            description: spec.description,
            inputSchema: Object.assign(Object.create(null), { type: "object", ...spec.inputSchema }),
            ...(spec.isDeferred !== undefined && { isDeferred: spec.isDeferred }),
            ...Object.fromEntries(TOOL_TRAITS.map((key) => [key, traitOf(spec, key)]).filter(([, value]) => value !== undefined)),
          });
        },
        call: async (input) => {
          if (!isObject(input)) throw new HooksError(`${name}: $.tool.call: input must be an object`);
          if (typeof input.tool !== "string" || input.tool.length === 0) throw new HooksError(`${name}: $.tool.call takes the event's input: { tool, ...args }`);
          return raise(mod, "tool.call", input);
        },
        check: (input) => (isObject(input) && typeof input.tool === "string" && input.tool.length > 0 && isObject(input.input)
          ? raise(mod, "tool.check", { tool: input.tool, input: input.input })
          : Promise.reject(new HooksError(`${name}: $.tool.check takes { tool, input }: the tool's name and its arguments, an object`))),
      }),
      // `Iu`
      mcp: Object.freeze({
        call: (server, tool, args = {}) => t("mcp.call", { server, tool, args }),
        connect: (server) => t("mcp.connect", { server }),
      }),
      // `rl`
      vcs: Object.freeze({
        detect: (args) => raise(mod, "vcs.detect", { path: underCwd(name, args?.path) }),
        diff: (args) => raise(mod, "vcs.diff", {
          path: underCwd(name, args?.path), vcs: args?.vcs, base: args?.base,
          ...(args?.paths !== undefined && { paths: args.paths }),
          ...(args?.isStatOnly !== undefined && { isStatOnly: args.isStatOnly }),
        }),
        isolate: (args) => raise(mod, "vcs.isolate", args),
        list: (args) => raise(mod, "vcs.list", isObject(args) ? { ...args, path: underCwd(name, args.path) } : args),
        status: (args) => raise(mod, "vcs.status", args),
        release: (args) => raise(mod, "vcs.release", args),
      }),
    };
    return Object.freeze($);
  }
  // `tk`: a relative `path` is under the session's working directory; the
  // hooks read it absolute, `.` and `..` resolved.
  function underCwd(plugin, path) {
    if (typeof path !== "string" || path === "" || isAbsolute(path)) return path;
    const parts = [];
    for (const part of `${hostAnswer(G.__op(plugin, "session.cwd", {}))}/${path}`.split("/")) {
      if (part === "" || part === ".") continue;
      if (part === "..") parts.pop();
      else parts.push(part);
    }
    return `/${parts.join("/")}`;
  }
  function timer(mod, ms, fn, repeats) {
    let live = true;
    const tick = () =>
      G.__sleep(ms).then(() => {
        if (!live || !mod.isLoaded) return;
        try {
          fn();
        } catch (error) {
          log(`${mod.name}: a timer threw ${thrownText(error)}`, "error");
        }
        if (repeats) tick();
        else live = false;
      });
    tick();
    return Object.freeze({ cancel: () => void (live = false) });
  }
  const picked = (value, keys) => Object.fromEntries(keys.filter((key) => value[key] !== undefined).map((key) => [key, value[key]]));
  // `oNi`, `er`
  const isBlocks = (value) => Array.isArray(value) && value.every((block) => typeof block === "object" && block !== null && typeof block.text === "string" &&
    Object.entries(block).every(([key, item]) => key === "text" || (key === "cache" && (item === undefined || typeof item === "boolean"))));
  // `ModelCompleteInput` (d.ts 337→339): a list that is no blocks is the
  // caller's messages (`promptMessages`); with them or with `tools` the
  // prompt a hook reads spells all their text, the tools first. Where
  // `from` leaves `model` out, `model` is the id that conversation runs on.
  function modelArgs(mod, args, method) {
    const { prompt, system, ...rest } = args;
    const asked = isBlocks(prompt) ? { prompt: prompt.map((block) => block.text).join(""), promptBlocks: prompt }
      : Array.isArray(prompt) ? { prompt: "", promptMessages: prompt } : { prompt };
    if (asked.promptMessages !== undefined || rest.tools !== undefined) {
      const spelled = hostAnswer(G.__op(mod.name, "model.spell", { tools: rest.tools, messages: asked.promptMessages, prompt: asked.prompt }));
      if (typeof spelled === "string") asked.prompt = spelled;
    }
    const told = isBlocks(system) ? { system: system.map((block) => block.text).join(""), systemBlocks: system } : { system };
    const input = { ...rest, ...asked, ...(Boolean(system) && told) };
    if (rest.from !== undefined || rest.tools !== undefined || asked.promptMessages !== undefined) {
      const own = hostAnswer(G.__op(mod.name, `${method}.check`, input));
      if (rest.model === undefined && typeof own === "string") input.model = own;
    }
    return input;
  }
  async function* modelStream(mod, args) {
    const input = modelArgs(mod, { ...args }, "model.stream");
    if (input.from === undefined && !handlersFor("model.complete", input, running).length) {
      return yield* streamed(mod, "model.stream", input);
    }
    const made = await runModelCall(mod, input);
    if (made?.isAnswered && made.text) yield { text: made.text };
    return made;
  }
  // `Bu`'s `complete` (d.ts 337→339): the chain of `model.complete`, whose
  // core is the host. A hook adds no `tools` to a call without. With
  // `from` the call continues a conversation: beneath the hooks on
  // `model.complete` those on `model.fork` hear it as a fork (`{ prompt,
  // effort? }`), and what they pass down is what is sent.
  async function modelCall(mod, args) {
    return runModelCall(mod, modelArgs(mod, { ...args }, "model.complete"));
  }
  function runModelCall(mod, input) {
    const continues = input.from !== undefined;
    const send = (request) => Promise.resolve(hostCall(mod, "model.complete", request)).then((made) => ({ value: made }));
    const spellTools = (tools) => hostAnswer(G.__op(mod.name, "model.spell", { tools, prompt: "" }));
    const core = (value) => {
      const { tools, ...rest } = value;
      let passed = input.tools === undefined ? rest : value;
      // A hook that swaps the tools and keeps the opening they spelled
      // sends the ones it swapped in.
      if (input.tools !== undefined && passed.tools !== undefined && !same(passed.tools, input.tools) && typeof passed.prompt === "string") {
        const opening = spellTools(input.tools);
        if (passed.prompt.startsWith(opening)) passed = { ...passed, prompt: spellTools(passed.tools) + passed.prompt.slice(opening.length) };
      }
      if (!continues) return send(passed);
      if (typeof passed.model !== "string" && input.model !== undefined) throw new HooksError(`${mod.name}: $.model.complete: takes a model beneath the hooks`);
      const asked = { prompt: passed.prompt, ...(passed.effort !== undefined && { effort: passed.effort }) };
      return chain("model.fork", asked, (forked) => send({ ...passed, prompt: forked.prompt, effort: forked.effort }), mod.origin);
    };
    return chain("model.complete", input, core, mod.origin).then((made) => {
      if (made.deny !== undefined) throw new HooksError(`${mod.name}: $.model.complete: ${made.deny}`);
      return made.value;
    });
  }
  // `as`: what a spawn request crosses as.
  function spawnRequest(request) {
    if (!isObject(request)) return request;
    return {
      argv: Array.isArray(request.argv) ? [...request.argv] : request.argv,
      ...(request.cwd !== undefined && { cwd: request.cwd }),
      ...(request.env !== undefined && { env: isObject(request.env) ? { ...request.env } : request.env }),
      ...(request.input !== undefined && { input: request.input }),
      ...(request.sandbox !== undefined && { sandbox: request.sandbox }),
    };
  }
  // `HookStream`: a generator with `result`, what beneath returned once the
  // stream was read to its end.
  function hookStream(generator) {
    let settle;
    let fail;
    let finished = false;
    let ended;
    const result = new Promise((yes, no) => {
      settle = yes;
      fail = no;
    });
    result.catch(() => {});
    const end = (step) => {
      if (step.done && !finished) {
        finished = true;
        ended = { value: step.value };
        settle(step.value);
      }
      return step;
    };
    const failed = (error) => {
      if (!finished) {
        finished = true;
        fail(error);
      }
      throw error;
    };
    return {
      next: (value) => generator.next(value).then(end, failed),
      return: (value) => generator.return(value).then((step) => {
        if (!finished) {
          finished = true;
          fail(new HooksError("the stream was closed before its end"));
        }
        return step;
      }),
      throw: (error) => generator.throw(error).then(end, failed),
      [Symbol.asyncIterator]() {
        return this;
      },
      result,
      // What the stream returned, once it was read to its end.
      get ended() {
        return ended;
      },
    };
  }
  // The child itself: started at the first pull, read piece by piece, killed
  // when the loop is left. `seen` hears how far it got.
  async function* child(mod, request, seen, node) {
    let outcome = "rejected";
    let returned;
    const handle = hostAnswer(G.__op(mod.name, "process.spawn.start", request));
    try {
      for (;;) {
        const step = hostAnswer(await G.__opAsync(mod.name, "process.spawn.next", { handle }));
        if (step.done === true) {
          seen("ran");
          outcome = "returned";
          returned = step.value;
          return step.value;
        }
        seen("started");
        yield step.value;
      }
    } finally {
      G.__op(mod.name, "process.spawn.close", { handle });
      writeEntry(node, { plugin: ENGINE_ORIGIN.plugin, tier: "core", event: "process.spawn", outcome, received: request, returned });
    }
  }
  // `process.spawn` streams: each hook above the child is a generator whose
  // `next(e)` is the stream beneath it. A hook's `{ deny }` rejects the call,
  // saying how far the child got (`rt`'s `$o`, 2.1.337 @334109707).
  function spawned(mod, request) {
    const e = plain(request);
    const handlers = handlersFor("process.spawn", e, running);
    let stage = "nothing";
    const seen = (now) => {
      stage = now;
    };
    // Each level writes its entry in a run of its own (`gt`), so a hook's
    // `next.trace` reads what ran beneath its latest next().
    async function* entered(handler, value, next, node) {
      let outcome = "rejected";
      let returned;
      try {
        returned = yield* handler.reg.hook(handler.mod.dollar, value, next);
        outcome = "returned";
        return returned;
      } finally {
        writeEntry(node, { plugin: handler.mod.name, tier: handler.mod.tier, event: "process.spawn", outcome, received: value, returned });
      }
    }
    const run = (index, value, node) => {
      if (index === handlers.length) return hookStream(child(mod, value, seen, node));
      const handler = handlers[index];
      const next = Object.assign((arg) => {
        const beneath = newRun();
        node.beneath = beneath;
        return run(index + 1, plain(arg), beneath);
      }, { event: "process.spawn", origin: mod.origin });
      Object.defineProperty(next, "trace", { get: () => traceOf(node.beneath), enumerable: true });
      return hookStream(entered(handler, value, Object.freeze(next), node));
    };
    if (handlers.length === 0) return run(0, e, newRun());
    async function* outer() {
      const made = yield* run(0, e, newRun());
      if (isObject(made) && made.deny !== undefined) throw new HooksError(`${mod.name}: $.process.spawn${STREAM_STAGES[stage]}: ${made.deny}`);
      return made;
    }
    return hookStream(outer());
  }

  // ---- Nouns the plugins provide ---------------------------------------------
  // The `engine.create` fold (2.1.337 `yre` @339323014, its steps `efi`
  // @339319424; in the hooks worker `Bn`, `Ln`, `jc`, `Mn`, `Cn`, `Jc`, `$n`):
  // each module hooking `engine.create` by name is a step, the first in list
  // order outermost, core's table innermost. A step's `next(e)` resolves to
  // `$` as built beneath it; what it returns is `$` with its own nouns added.
  // Between steps the table crosses as descriptors, `{ owner, methods,
  // streams?, withheldBy? }`. A call on a plugin's noun is the event
  // `<noun>.<method>`, which other plugins may hook; its core is the method
  // of the object the provider returned.
  const CORE = "core"; // `N8t`
  const STAFF_NOUNS = ["flag", "decision", "feedback"]; // `pu`
  const PROTO_NOUN = "__proto__"; // `Cit`
  const MANAGED_TIERS = ["prepend", "append"]; // `wit`
  const ENGINE_ORIGIN = Object.freeze({ plugin: "engine", tier: "core" }); // `u1e`
  // `c3e`
  const NEXT_STATE = Object.freeze({
    uncalled: "answered with no next(e) call that reached the engine, which withholds every noun added beneath it",
    failed: "answered after its next(e) failed, which withholds every noun added beneath it",
    pending: "answered before its next(e) settled, which withholds every noun added beneath it",
  });
  // `zCo`
  const TIER_RULE = Object.freeze({
    user: "; it runs in the user tier (no managed source vouches for the copy it loaded from), where a plugin adds nouns and withholds none",
    builtin: "; it runs in the builtin tier, where a plugin adds nouns and withholds none",
  });
  // `$o`: how far a stream got when a hook withheld its result.
  const STREAM_STAGES = Object.freeze({ nothing: "", started: " started, and a plugin withheld its result", ran: " ran, and a plugin withheld its result" });
  // `Fn`/`to`: keys a stub answers nothing for.
  const NOT_METHODS = ["then", "toJSON", "constructor", "valueOf", "toString", "inspect", "nodeType", "$$typeof", "asymmetricMatch"];
  const EMPTY = Object.freeze(Object.create(null)); // `De`
  // The table `$` was last built from (`lastTable`), who ended that fold
  // without next (`lastEndedBy`), and who added each noun (`lastOwners`).
  let nounTable;
  let lastEndedBy;
  let nounOwners = new Map();
  // The object each noun's provider returned (`own`), by noun.
  const provided = new Map();
  const protoNoted = new Set();
  const dict = (entries) => {
    const out = Object.create(null);
    for (const [key, value] of entries) out[key] = value;
    return out;
  };
  // `KHo`: core's own nouns, as the innermost step answers them (the ones
  // this build's core `$` holds).
  function coreTable(core) {
    return dict(Array.from(CORE_NOUNS).filter((noun) => noun !== "plugin" && !STAFF_NOUNS.includes(noun) && isObject(core?.[noun]))
      .map((noun) => [noun, { owner: CORE, methods: Object.keys(core[noun]) }]));
  }
  // `mm`: an async generator function, whichever realm made it.
  const isAsyncGenerator = (fn) => {
    try {
      return typeof fn === "function" && (tag(fn) === "[object AsyncGeneratorFunction]" || fn.constructor?.name === "AsyncGeneratorFunction");
    } catch {
      return false;
    }
  };
  const sameList = (a = [], b = []) => a.length === b.length && a.every((item, index) => item === b[index]);
  // `Nci`
  const sameEntry = (a, b) => a.owner === b.owner && sameList(a.methods, b.methods) && sameList(a.streams, b.streams) && sameList(a.withheldBy, b.withheldBy);
  // `lwe`: an entry with the withholdings of `gone` lifted.
  function lifted(entry, gone) {
    const { withheldBy, ...rest } = entry;
    const left = (withheldBy ?? []).filter((name) => !gone.has(name));
    return left.length === 0 ? rest : { ...rest, withheldBy: left };
  }
  const last = (list) => (list === undefined || list.length === 0 ? undefined : list[list.length - 1]);
  // `dwe`: who withholds what in one fold, the outermost last.
  function withholding(table, endedBy, order) {
    const by = new Map();
    let ended = endedBy;
    for (const [noun, entry] of Object.entries(table)) if (entry.withheldBy !== undefined) by.set(noun, [...entry.withheldBy]);
    const rank = (name) => order.indexOf(name);
    return {
      withhold(noun, plugin) {
        const held = by.get(noun) ?? [];
        if (held.includes(plugin)) return;
        const at = held.findIndex((other) => rank(other) < rank(plugin));
        by.set(noun, at === -1 ? [...held, plugin] : [...held.slice(0, at), plugin, ...held.slice(at)]);
      },
      end(plugin) {
        if (ended === undefined) ended = plugin;
      },
      lift(plugin) {
        for (const [noun, held] of by) {
          const left = held.filter((other) => other !== plugin);
          if (left.length === 0) by.delete(noun);
          else by.set(noun, left);
        }
        if (ended === plugin) ended = undefined;
      },
      withholders: (noun) => by.get(noun) ?? [],
      endedBy: () => ended,
      suppressed() {
        const out = dict([]);
        if (ended !== undefined) out["*"] = ended;
        for (const [noun, held] of by) {
          const holder = last(held);
          if (holder !== undefined) out[noun] = holder;
        }
        return out;
      },
    };
  }
  // `$gi`: a method name no hook could register on.
  let ID_JOINED;
  try {
    ID_JOINED = new RegExp("^[\\p{ID_Start}$_][\\p{ID_Continue}$\\u200C\\u200D]*$", "u");
  } catch {
    ID_JOINED = /^[A-Za-z$_][\w$\u200C\u200D]*$/;
  }
  const IGNORABLE = /[\u00AD\u034F\u061C\u115F\u1160\u17B4\u17B5\u180B-\u180F\u200B-\u200F\u202A-\u202E\u2060-\u206F\u3164\uFE00-\uFE0F\uFEFF\uFFA0\uFFF0-\uFFF8]/;
  function methodNameProblem(name) {
    if (EVENTS.includes(name)) return "which is an event of the engine's; name the method otherwise";
    const parts = name.split(".");
    return parts.length === 2 && parts.every((part) => ID_JOINED.test(part)) && IGNORABLE.test(name) ? "which no hook can name" : undefined;
  }
  // `ht`, `Kc`: a withheld noun, whose every method rejects.
  const isMethodKey = (key) => typeof key === "string" && !NOT_METHODS.includes(key);
  function stub(noun, by) {
    return new Proxy(EMPTY, {
      get: (_, method) => (isMethodKey(method) ? () => Promise.reject(new HooksError(`$.${noun}.${method}: removed by plugin \`${by}\``)) : undefined),
    });
  }
  const everyStub = (by) => new Proxy(EMPTY, { get: (_, noun) => (isMethodKey(noun) ? stub(noun, by) : undefined) });
  // `jn`: what an `on("*")` step finds on `$`: nothing it may call.
  function observedNoun(mod, noun, entry) {
    const out = Object.create(null);
    for (const method of entry.methods)
      out[method] = () => {
        throw new HooksError(`${mod.name}: $.${noun}.${method} is not callable from an engine.create step registered through on("*"); hook engine.create by name to compose nouns`);
      };
    return Object.freeze(out);
  }
  // `Yo`: one noun of a module's `$`.
  function nounObject(mod, noun, entry, frame) {
    const by = last(entry.withheldBy);
    if (by !== undefined) return stub(noun, by);
    if (entry.owner === CORE) return mod.core[noun];
    return callerNoun(mod, noun, entry, frame);
  }
  // `Mn`: `$` as the steps beneath built it, each object remembered so a
  // step that passes it on passes its descriptor.
  function tableObjects(mod, table, beneath, isObserving) {
    const out = Object.create(null);
    out.plugin = mod.core.plugin;
    for (const [noun, entry] of Object.entries(table)) {
      const made = isObserving && entry.withheldBy === undefined ? observedNoun(mod, noun, entry) : nounObject(mod, noun, entry, undefined);
      if (made === undefined) continue;
      out[noun] = made;
      beneath.set(made, { name: noun, descriptor: entry });
    }
    return out;
  }
  // `jc`, `_n`: what a step returned, as descriptors; the objects it added
  // are kept as its provided nouns.
  function descriptorsOf(mod, made, beneath) {
    if (typeof made !== "object" || made === null)
      throw new HooksError(`${mod.name}: engine.create must return $ ({ ...await next(e), <noun>: { <event>() {} } }), not ${typeof made}`);
    const out = Object.create(null);
    for (const [noun, value] of Object.entries(made)) {
      if (noun === "plugin") {
        if (value === mod.core.plugin) continue;
        throw new HooksError(`${mod.name}: engine.create returned $.plugin changed; it is this plugin's identity, not a noun`);
      }
      // `UCo`: said once per plugin and environment.
      if (noun === PROTO_NOUN) {
        const key = `${mod.name} ${mod.environmentId}`;
        if (!protoNoted.has(key)) {
          protoNoted.add(key);
          log(`${mod.name}: engine.create added $.__proto__; that name cannot be a noun (a step that copies $ by assignment loses it)`, "error");
        }
        continue;
      }
      const known = typeof value === "object" && value !== null ? beneath.get(value) : undefined;
      if (known !== undefined && known.name === noun) {
        out[noun] = known.descriptor;
        continue;
      }
      if (typeof value !== "object" || value === null) throw new HooksError(`${mod.name}: $.${noun} must be an object of methods, not ${typeof value}`);
      const methods = [];
      for (const [method, fn] of Object.entries(value)) {
        if (typeof fn !== "function")
          throw new HooksError(`${mod.name}: $.${noun}.${method} is not a function; an interface is an object of methods (a value another plugin can call)`);
        methods.push(method);
      }
      const streams = methods.filter((method) => isAsyncGenerator(value[method]));
      mod.provides.set(noun, { object: value, streams });
      out[noun] = { owner: mod.name, methods, ...(streams.length > 0 && { streams }) };
    }
    return out;
  }
  // What `next` is at `engine.create`: no budget meters it.
  function engineNext(mod, call) {
    const next = (arg) => call(arg);
    next.to = (arg, ...tiers) => {
      if (tiers.length === 0) throw new HooksError(`${mod.name}: next.to() names no tier`);
      const may = TIER_CONTINUES[mod.tier];
      for (const tier of [...tiers].reverse()) {
        if (!TIER_CONTINUES.prepend.includes(tier))
          throw new HooksError(`${mod.name}: next.to names "${String(tier)}", which is not a tier a dispatch continues at (user, append, builtin, core)`);
        if (may.length === 0)
          throw new HooksError(`${mod.name}: next.to is available to managed plugins (prependPlugins / appendPlugins) only, not to a ${mod.tier} hook`);
        if (!may.includes(tier))
          throw new HooksError(`${mod.name}: next.to("${tier}") skips nothing from ${mod.tier}; a ${mod.tier} hook may continue at ` + may.join(", "));
      }
      return call(arg);
    };
    next.is = (pattern) => selects(pattern, "engine.create");
    next.event = "engine.create";
    next.origin = ENGINE_ORIGIN;
    Object.defineProperty(next, "budget", { get: () => Object.freeze({ ms: 0, remainingMs: Infinity }), enumerable: true });
    return Object.freeze(next);
  }
  // `Bn`: a hook on `engine.create` by name gets `$` as the empty table and
  // builds on what its `next(e)` answers.
  function stepHook(mod, reg, below) {
    return async (e) => {
      const beneath = new WeakMap();
      const next = engineNext(mod, (arg) => Promise.resolve(below(arg)).then((table) => tableObjects(mod, table, beneath, false)));
      return descriptorsOf(mod, await reg.hook(EMPTY, e, next), beneath);
    };
  }
  // `Ln`: a hook that hears `engine.create` through a pattern observes it:
  // what is beneath runs whatever it does.
  function observerHook(mod, reg, below) {
    const warn = (text) => log(`hooks module ${mod.name}: the on("${reg.pattern}") hook ${text}`, "warn");
    return async (e) => {
      let ran;
      let viewed;
      let objects;
      const beneath = () => {
        if (ran === undefined) ran = Promise.resolve(below(e));
        return ran;
      };
      const view = () => {
        if (viewed === undefined) viewed = beneath().then((table) => (objects = tableObjects(mod, table, new WeakMap(), true)));
        return viewed;
      };
      try {
        const made = await reg.hook(EMPTY, e, engineNext(mod, view));
        if (viewed === undefined) warn("never called next at engine.create; what is beneath runs");
        else if (made !== objects) warn("returned something other than next(e) at engine.create, which it only observes; ignored");
      } catch (error) {
        warn(`failed at engine.create (${textOf(error)}); passed on`);
      }
      return beneath();
    };
  }
  const hooksCreate = (mod) => mod.registrations.some((reg) => hears(reg.pattern, "engine.create", false));
  // One module's step (`efi`): its hooks, then the checks of what it did to
  // the table beneath.
  async function foldStep(fold, index, mod, below, e) {
    const { hooking, beneath, withheld, owners, userPlugins, ousted } = fold;
    let state = NEXT_STATE.uncalled;
    let ran;
    let fromBelow;
    const runBelow = (arg) => {
      if (ran === undefined) {
        state = NEXT_STATE.pending;
        ran = Promise.resolve(below(arg)).then((table) => (fromBelow = table), (error) => {
          state = NEXT_STATE.failed;
          throw error;
        });
      }
      return ran;
    };
    mod.provides = new Map();
    // The module's own clauses, the first registered outermost (`ni`).
    let inner = runBelow;
    for (const reg of mod.registrations.filter((reg) => hears(reg.pattern, "engine.create", false)).reverse())
      inner = reg.pattern === "engine.create" ? stepHook(mod, reg, inner) : observerHook(mod, reg, inner);
    const made = await inner(e);
    const managed = MANAGED_TIERS.includes(mod.tier);
    const rule = TIER_RULE[mod.tier === "builtin" ? "builtin" : "user"];
    if (fromBelow === undefined && !managed) throw new HooksError(`${mod.name}: engine.create ${state}${rule}`);
    if (fromBelow === undefined && index < hooking.length - 1) withheld.end(mod.name);
    const under = fromBelow ?? beneath;
    const out = Object.assign(Object.create(null), made);
    for (const [noun, entry] of Object.entries(under)) {
      const isLeft = !Object.hasOwn(made, noun);
      if (isLeft && !managed && entry.owner === mod.name && entry.withheldBy !== undefined) {
        out[noun] = entry;
        continue;
      }
      if (isLeft && !managed) throw new HooksError(`${mod.name}: engine.create withheld $.${noun}, added by ${entry.owner}${rule}`);
      if (isLeft) {
        withheld.withhold(noun, mod.name);
        out[noun] = { ...entry, withheldBy: [...withheld.withholders(noun)] };
      }
    }
    for (const [noun, entry] of Object.entries(made)) {
      const was = Object.hasOwn(under, noun) ? under[noun] : undefined;
      if (was !== undefined && sameEntry(was, entry)) continue;
      const others = was?.withheldBy?.filter((name) => name !== mod.name) ?? [];
      const adder = owners.get(noun);
      const adders = adder === undefined ? [] : [adder];
      const isOwn = adder === mod.name;
      if (was !== undefined && others.length > 0 && isOwn) {
        out[noun] = was;
        continue;
      }
      // A managed step takes a name a person's plugin added: the person's
      // plugin is ousted (no contract registry reserves names in 2.1.337).
      const takes = adders.every((other) => managed && userPlugins.has(other));
      for (const other of takes ? adders : [])
        if (!ousted.has(other))
          ousted.set(other, `${other}: engine.create added $.${noun}, which ${mod.name} returns too; a name both return is the seated plugin's`);
      if (adders.length > 0 && !isOwn && !takes) {
        const said = others.length > 0 || was === undefined;
        throw new HooksError(`${mod.name}: engine.create replaced $.${noun}, added by ${adders.join(", ")}`
          + (said ? ` (withheld by ${last(others) ?? withheld.endedBy()})` : "") + "; to change what a method does, hook the method");
      }
      for (const method of entry.methods) {
        const problem = methodNameProblem(`${noun}.${method}`);
        if (problem !== undefined) throw new HooksError(`${mod.name}: engine.create added $.${noun}.${method}, ${problem}`);
      }
      owners.set(noun, mod.name);
    }
    return out;
  }
  // One pass of the fold over `building`; a step that fails is skipped (what
  // is beneath it passes up) and named in `failures`, first failed first.
  async function foldOnce(building, beneath, endedBy, order, owned) {
    const hooking = building.filter(hooksCreate);
    const owners = new Map(owned);
    for (const noun of Object.keys(beneath)) if (beneath[noun].owner === CORE) owners.set(noun, CORE);
    for (const [noun, entry] of Object.entries(beneath)) owners.set(noun, entry.owner);
    const fold = {
      hooking, beneath, owners,
      withheld: withholding(beneath, endedBy, order),
      userPlugins: new Set(mods.filter((mod) => mod.tier === "user").map((mod) => mod.name)),
      ousted: new Map(),
      failures: [],
    };
    let run = () => Promise.resolve(beneath);
    for (let index = hooking.length - 1; index >= 0; index--) {
      const mod = hooking[index];
      const below = run;
      run = async (e) => {
        let ran;
        const once = (arg) => {
          if (ran === undefined) ran = below(arg);
          return ran;
        };
        try {
          return await foldStep(fold, index, mod, once, e);
        } catch (error) {
          const text = textOf(error);
          fold.failures.push({ mod, reason: text.startsWith(`${mod.name}: `) ? text : `${mod.name}: ${text}` });
          failed({ error, handler: { mod }, event: "engine.create", effect: ran === undefined ? SKIPPED : KEPT, cause: {} });
          return once(e);
        }
      };
    }
    const table = await run(Object.freeze({ plugins: Object.freeze(building.map((mod) => mod.name)) }));
    return { ...fold, table };
  }
  // `eNi`: what a module registered on, held to the table `$` was built from.
  function checkBuilt(mod, table) {
    const events = [...EVENTS, ...Object.entries(table).flatMap(([noun, entry]) => (entry.owner === CORE ? [] : entry.methods.map((method) => `${noun}.${method}`)))];
    for (const { pattern } of mod.registrations) {
      if ((pattern.startsWith("!") ? pattern.slice(1) : pattern).startsWith("__proto__.")) continue;
      if (isGlob(pattern)) {
        const negated = pattern.startsWith("!");
        if (!events.some((event) => selects(negated ? pattern.slice(1) : pattern, event)))
          throw new HooksError(`${mod.name}: registered on("${pattern}"), ` + (negated ? "whose negated pattern selects no event" : "which selects no event"));
        continue;
      }
      if (EVENTS.includes(pattern)) continue;
      const dot = pattern.indexOf(".");
      const noun = pattern.slice(0, dot);
      const method = pattern.slice(dot + 1);
      const entry = Object.hasOwn(table, noun) ? table[noun] : undefined;
      if (entry === undefined)
        throw new HooksError(NOUNS.has(noun) ? `${mod.name}: registered "${pattern}", which is not an event` : `${mod.name}: registered ${pattern}, but no loaded plugin provides $.${noun}`);
      if (entry.owner === CORE) throw new HooksError(`${mod.name}: registered ${pattern}, which is a call on core's $.${noun} that is not an event`);
      if (!entry.methods.includes(method)) throw new HooksError(`${mod.name}: registered ${pattern}, but $.${noun} (${entry.owner}) has no method ${method}`);
    }
  }
  // `$n`: a module's `$`, frozen: its identity, then every noun of the table
  // (a withheld one as a stub), then a stub for each suppressed name.
  function finalize(mod, table, suppressed) {
    const dollar = Object.create(null);
    dollar.plugin = mod.core.plugin;
    for (const [noun, entry] of Object.entries(table)) {
      const made = nounObject(mod, noun, entry, undefined);
      if (made !== undefined) dollar[noun] = made;
    }
    for (const [noun, by] of Object.entries(suppressed)) if (noun !== "*" && noun !== "plugin" && !Object.hasOwn(table, noun)) dollar[noun] = stub(noun, by);
    if (suppressed["*"] !== undefined) Object.setPrototypeOf(dollar, everyStub(suppressed["*"]));
    mod.dollar = Object.freeze(dollar);
    mod.nounTable = table;
    mod.nouns = Object.keys(table).filter((noun) => table[noun].owner !== CORE && table[noun].withheldBy === undefined);
    mod.isLoaded = true;
  }
  // A module that leaves: its hooks hear nothing more, its nouns and what it
  // withheld go with it (`gK`), and its providers' signals fire.
  function dropModule(mod) {
    const index = mods.indexOf(mod);
    if (index !== -1) mods.splice(index, 1);
    mod.isLoaded = false;
    for (const cut of mod.cuts) cut.abort(new HooksError(`${mod.name}: the op was aborted: the plugin's environment was unloaded`));
    mod.cuts.clear();
    for (const [noun, held] of provided) if (held.mod === mod) provided.delete(noun);
    if (nounTable === undefined) return;
    const gone = new Set([mod.name]);
    nounTable = dict(Object.entries(nounTable).filter(([, entry]) => entry.owner !== mod.name).map(([noun, entry]) => [noun, lifted(entry, gone)]));
    if (lastEndedBy === mod.name) lastEndedBy = undefined;
    for (const [noun, owner] of nounOwners) if (owner === mod.name) nounOwners.delete(noun);
  }
  // `yre`: fold and build `$` for the modules just loaded, on the table as
  // it stands. A step that fails unloads its module and the fold runs again
  // without it; a module whose registrations the table refutes is unloaded.
  async function build(names) {
    const failures = [];
    let building = mods.filter((mod) => names.includes(mod.name) && !mod.isLoaded);
    const discard = (mod, stage, reason) => {
      failures.push({ plugin: mod.name, stage, reason });
      building = building.filter((other) => other !== mod);
      dropModule(mod);
    };
    const core = building[0]?.core;
    if (core === undefined) return { built: [], failed: failures, interfaces: interfaces() };
    if (nounTable === undefined) nounTable = coreTable(core);
    // `n3e`: beneath is the table as it stands, less what these plugins added.
    const gone = new Set(building.map((mod) => mod.name));
    const beneath = coreTable(core);
    for (const noun of Object.keys(beneath)) if (Object.hasOwn(nounTable, noun)) beneath[noun] = lifted(nounTable[noun], gone);
    for (const [noun, entry] of Object.entries(nounTable)) {
      const kept = lifted(entry, gone);
      if (!gone.has(entry.owner) || kept.withheldBy !== undefined) beneath[noun] = kept;
    }
    const owned = new Map([...nounOwners].filter(([, owner]) => !gone.has(owner)));
    const endedBy = lastEndedBy !== undefined && !gone.has(lastEndedBy) ? lastEndedBy : undefined;
    for (;;) {
      if (building.length === 0) return { built: [], failed: failures, interfaces: interfaces() };
      const order = mods.map((mod) => mod.name);
      let folded;
      try {
        folded = await foldOnce(building, beneath, endedBy, order, owned);
      } catch (error) {
        const why = `outside any plugin's hook: ${textOf(error)}`;
        log(`engine.create failed ${why}; nothing built`, "error");
        for (const mod of [...building]) discard(mod, "outside", why);
        return { built: [], failed: failures, interfaces: interfaces() };
      }
      const [first] = folded.failures;
      if (first !== undefined) {
        discard(first.mod, "engine.create", first.reason);
        continue;
      }
      if (folded.ousted.size > 0) {
        const [[name, reason]] = [...folded.ousted];
        const mod = building.find((other) => other.name === name);
        if (mod !== undefined) {
          discard(mod, "engine.create", reason);
          continue;
        }
      }
      let table = folded.table;
      const refused = [];
      for (const mod of building) {
        try {
          checkBuilt(mod, table);
        } catch (error) {
          refused.push([mod, textOf(error)]);
          folded.withheld.lift(mod.name);
          table = dict(Object.entries(table).filter(([, entry]) => entry.owner !== mod.name).map(([noun, entry]) => [noun, lifted(entry, new Set([mod.name]))]));
        }
      }
      for (const [mod, reason] of refused) discard(mod, "the $ build", reason);
      // `Wci`: a withholding by a plugin no longer here is lifted.
      const here = mods.map((mod) => mod.name);
      table = dict(Object.entries(table).map(([noun, entry]) => [noun, lifted(entry, new Set((entry.withheldBy ?? []).filter((name) => !here.includes(name))))]));
      const suppressed = folded.withheld.suppressed();
      for (const mod of building) {
        finalize(mod, table, suppressed);
        for (const [noun, held] of mod.provides) if (table[noun]?.owner === mod.name) provided.set(noun, { mod, ...held });
      }
      // `tfi`
      const listed = Object.entries(table).filter(([, entry]) => entry.owner !== CORE && entry.withheldBy === undefined)
        .map(([noun, { owner, methods }]) => `$.${noun} (${owner}: ${methods.join(", ") || "no methods"})`);
      const held = Object.entries(suppressed).map(([noun, by]) => (noun === "*"
        ? `${by} ended the fold without next (${folded.hooking.length - 1 - folded.hooking.findIndex((mod) => mod.name === by)} step(s) inside it never ran)`
        : `$.${noun} suppressed by ${by}`));
      log(`engine.create: ${listed.length === 0 ? "no plugin-provided interfaces" : listed.join("; ")}${held.length === 0 ? "" : `; ${held.join("; ")}`}; $ built for ${building.map((mod) => mod.name).join(",") || "nobody"}`);
      nounTable = table;
      lastEndedBy = folded.withheld.endedBy();
      nounOwners = new Map([...folded.owners].filter(([, owner]) => owner !== CORE && here.includes(owner)));
      return { built: building.map((mod) => mod.name), failed: failures, interfaces: interfaces() };
    }
  }
  // `X5e`: the nouns the plugins provide now, as the host lists them.
  const interfaces = () => Object.entries(nounTable ?? {}).filter(([, entry]) => entry.owner !== CORE && entry.withheldBy === undefined)
    .map(([name, { owner, methods }]) => ({ name, owner, methods: [...methods] }));

  // ---- Calls on a plugin's noun (`interface.call`, `Bx`, `UYo`) --------------
  // `Hvs`, `Bvs`, `iqe`, `hqe`: the loop a call was asked in, as the event
  // its caller's hook was handling names it; a hook on a noun's event hands
  // on its dispatch's loop. Nothing once the hook settled.
  const LOOP_TOOL = /^(tool\.(call|run|check|judge)|agent\.spawn|classic\.PreToolUse)$/;
  const LOOP_AGENT = /^(turn\.(start|step|recache|complete)|tool\.offer|agent\.report|prompt\.(attachment|mention)|session\.compact)$/;
  function agentOf(event, e) {
    if (!isObject(e)) return undefined;
    if (event === "agent.spawn" || event === "vcs.isolate") return e.parentAgentId;
    return event.startsWith("classic.") && event !== "classic.PreToolUse" ? e.agent_id : e.agentId;
  }
  function loopOf(frame) {
    if (frame === undefined || !frame.isOpen) return undefined;
    const { event, e } = frame;
    const isTool = LOOP_TOOL.test(event);
    if (!isTool && !LOOP_AGENT.test(event) && !event.startsWith("classic.")) return frame.loop;
    const agentId = agentOf(event, e);
    const id = isTool && isObject(e) ? e.tool_use_id : undefined;
    return { ...(typeof agentId === "string" && { agentId }), ...(typeof id === "string" && id !== "" && { tool_use_id: id }) };
  }
  // `W7s`'s caller (2.1.337 @339252800): the plugin whose call a hook
  // serves, as the origin it was raised with names it; none for the
  // engine's own events or the plugin's own calls.
  const callerOf = (mod, frame) => {
    const origin = frame?.origin;
    const plugin = isObject(origin) ? origin.plugin : undefined;
    return typeof plugin === "string" && plugin !== mod.name && !(plugin === "engine" && origin.tier === "core") ? plugin : undefined;
  };
  // `IBt` (2.1.337 @339244977): `$.prompt.media` answers a hook on the
  // `prompt.submit` in flight that lists the item: the frame's own ids,
  // while the hook has not settled.
  function promptMedia(mod, request, frame) {
    const open = frame !== undefined && frame.isOpen && frame.event === "prompt.submit" && isObject(frame.e) && Array.isArray(frame.e.attachments);
    const listed = open ? frame.e.attachments.flatMap((item) => (isObject(item) && typeof item.id === "string" ? [item.id] : [])) : [];
    const args = isObject(request) ? request : {};
    return Promise.resolve().then(() => hostCall(mod, "prompt.media", { id: args.id, ...(args.offset !== undefined && { offset: args.offset }), listed }));
  }
  const promptIn = (mod, frame) => Object.freeze({ ...mod.dollar.prompt, media: (request) => promptMedia(mod, request, frame) });
  // A hook's `$`: its plugin nouns answer for the frame the hook runs in,
  // and its records count against the budget it shares with its caller.
  function dollarIn(mod, frame) {
    const caller = callerOf(mod, frame);
    const nouns = mod.nouns ?? [];
    const media = frame?.event === "prompt.submit";
    if (frame === undefined || (nouns.length === 0 && caller === undefined && !media)) return mod.dollar;
    if (frame.dollar === undefined) {
      const made = Object.create(Object.getPrototypeOf(mod.dollar));
      for (const key of Object.keys(mod.dollar))
        made[key] = nouns.includes(key) ? callerNoun(mod, key, mod.nounTable[key], frame)
          : key === "telemetry" && caller !== undefined ? telemetryNoun(mod, caller)
            : key === "prompt" && media ? promptIn(mod, frame)
              : mod.dollar[key];
      frame.dollar = Object.freeze(made);
    }
    return frame.dollar;
  }
  // A signal handed to a provider (`AbortSignal`'s face): it fires at the
  // caller's signal, an early exit, or the provider's unload.
  function makeSignal() {
    let aborted = false;
    let reason;
    const listeners = [];
    const signal = Object.freeze(Object.create(null, {
      aborted: { get: () => aborted, enumerable: true },
      reason: { get: () => reason, enumerable: true },
      addEventListener: { value: (type, listener) => void (type === "abort" && typeof listener === "function" && listeners.push(listener)) },
      removeEventListener: {
        value: (type, listener) => {
          const at = listeners.indexOf(listener);
          if (at !== -1) listeners.splice(at, 1);
        },
      },
      throwIfAborted: {
        value: () => {
          if (aborted) throw reason;
        },
      },
    }));
    const abort = (why) => {
      if (aborted) return;
      aborted = true;
      reason = why;
      for (const listener of listeners.splice(0)) {
        try {
          listener(Object.freeze({ type: "abort" }));
        } catch (error) {
          log(`an abort listener threw ${thrownText(error)}`, "warn");
        }
      }
    };
    return { signal, abort };
  }
  // `$d`: the caller's signal reaches the provider's.
  function follow(signal, cut) {
    if (signal === null || typeof signal !== "object") return () => {};
    try {
      if (signal.aborted === true) {
        cut.abort(signal.reason);
        return () => {};
      }
      const listener = () => cut.abort(signal.reason);
      signal.addEventListener("abort", listener);
      return () => signal.removeEventListener("abort", listener);
    } catch {
      return () => {};
    }
  }
  // `Jc`'s call: the provider's method, handed `{ signal }` when it streams
  // or its second parameter has no default.
  function provide({ owner, noun, method, value, signal, isStream }) {
    const held = provided.get(noun);
    if (held === undefined || held.mod.name !== owner || !held.mod.isLoaded) throw new HooksError(`${owner} provides no interface named ${noun}`);
    const fn = held.object[method];
    if (typeof fn !== "function") throw new HooksError(`$.${noun} (${owner}) has no method ${method}`);
    if (held.streams.includes(method) !== isStream)
      throw new HooksError(`$.${noun}.${method} (${owner}) ` + (isStream ? "answers once, and was read as a stream" : "streams, and was called for one answer"));
    let length;
    try {
      length = fn.length;
    } catch {}
    if (!isStream && !(typeof length === "number" && length > 1)) return { made: fn.call(held.object, plain(value)), release: () => {} };
    const cut = makeSignal();
    const unlink = follow(signal, cut);
    held.mod.cuts.add(cut);
    const release = () => {
      unlink();
      held.mod.cuts.delete(cut);
    };
    try {
      return { made: fn.call(held.object, plain(value), Object.freeze({ signal: cut.signal })), cut, release };
    } catch (error) {
      release();
      throw error;
    }
  }
  const nounOrigin = (mod, loop) => (loop === undefined ? mod.origin : Object.freeze({ ...mod.origin, ...loop }));
  function notAnObject(mod, event, e) {
    const heard = handlersFor(event, e, running).map((handler) => handler.mod.name);
    return heard.length === 0 ? undefined : new HooksError(`${mod.name}: $.${event}: its input is no object, which the hooks on it (${heard.join(", ")}) take as e; pass one`);
  }
  // `Bx` for `<noun>.<method>`: the hooks see `{ value }` or `{ deny }`.
  function nounCall({ mod, frame, owner, noun, method, args, signal }) {
    const event = `${noun}.${method}`;
    const e = args[0] ?? {};
    const loop = loopOf(frame);
    if (!isObject(e)) {
      const refused = notAnObject(mod, event, e);
      if (refused !== undefined) return Promise.reject(refused);
    }
    // `nAd`/`hYe` (2.1.337 @329761411, the served call @339305081): a
    // provider that has not answered within ten seconds fails the call.
    const core = (value) => {
      const { made, release } = provide({ owner, noun, method, value, signal, isStream: false });
      const clock = budget(PROVIDER_MS, `$.${noun}.${method}: ${owner} did not answer within ${PROVIDER_MS}ms`);
      return Promise.race([Promise.resolve(made), clock.expired])
        .finally(() => {
          clock.clear();
          release();
        })
        .then((answer) => ({ value: plain(answer) }));
    };
    return chain(event, e, core, nounOrigin(mod, loop), undefined, loop).then((made) => {
      if (made.deny !== undefined) throw new HooksError(`${mod.name}: $.${event}: ${made.deny}`);
      return made.value;
    });
  }
  // One hook on a streaming noun's event (`Wf`): a generator whose `next(e)`
  // is the stream beneath it; it yields chunks and returns `{ value }` or
  // `{ deny }`, or nothing once it read its `next` stream to the end.
  async function* streamHook(handler, event, e, below, origin, loop, node) {
    const { mod, reg } = handler;
    const frame = { event, e, loop, isOpen: true, origin };
    let read;
    const next = Object.assign((arg) => {
      if (!isObject(arg)) throw new HooksError(`${mod.name}: next() takes the event's argument: next(e) passes it on, next({ ...e, x }) rewrites it`);
      read = below(plain(arg));
      return read;
    }, { event, origin, is: (pattern) => selects(pattern, event) });
    Object.defineProperty(next, "trace", { get: () => (node === undefined ? NO_TRACE : traceOf(node.beneath)), enumerable: true });
    Object.freeze(next);
    let outcome = "rejected";
    let returned;
    let yielded = false;
    running.add(reg);
    try {
      try {
        const it = reg.hook(dollarIn(mod, frame), e, next);
        if (it === null || (typeof it !== "object" && typeof it !== "function"))
          throw new TypeError(`a hook on a streaming event returns its async generator; got ${it === null ? "null" : typeof it}`);
        if (typeof it.next !== "function") throw new TypeError("a hook on a streaming event returns its async generator; got an object without next()");
        let made;
        for (;;) {
          const step = await it.next();
          if (step === null || typeof step !== "object" || step.done === true) {
            made = step?.value;
            break;
          }
          yielded = true;
          yield plain(step.value);
        }
        if (made === undefined) {
          const ended = read?.ended;
          if (ended !== undefined) {
            outcome = "passed";
            returned = ended.value;
            return ended.value;
          }
          throw new HooksError("returned no result (and read no next() stream to its end)");
        }
        const problem = opResult(made, e);
        if (problem !== undefined) throw new HooksError(`returned ${problem}`);
        outcome = "returned";
        returned = plain(made);
        return returned;
      } catch (error) {
        if (yielded) throw error;
        failed({ error, handler, event, effect: SKIPPED, cause: {} });
        const beneath = read ?? below(e);
        for (;;) {
          const step = await beneath.next();
          if (step.done) {
            outcome = read === undefined ? "skipped" : "kept";
            returned = read === undefined ? undefined : step.value;
            return step.value;
          }
          yield step.value;
        }
      }
    } finally {
      frame.isOpen = false;
      running.delete(reg);
      if (node !== undefined) writeEntry(node, { plugin: mod.name, tier: mod.tier, event, outcome, received: e, returned });
    }
  }
  // `UYo` for a noun's streaming method: a HookStream whose `result` is the
  // method's return value.
  function nounStream({ mod, frame, owner, noun, method, args, signal }) {
    const event = `${noun}.${method}`;
    const e = args[0] ?? {};
    const loop = loopOf(frame);
    if (!isObject(e)) {
      const refused = notAnObject(mod, event, e);
      if (refused !== undefined) throw refused;
    }
    const origin = nounOrigin(mod, loop);
    const handlers = handlersFor(event, plain(e), running);
    let stage = "nothing";
    async function* bottom(value) {
      const { made, cut, release } = provide({ owner, noun, method, value, signal, isStream: true });
      let done = false;
      try {
        for (;;) {
          const step = await made.next();
          if (step.done) {
            done = true;
            stage = "ran";
            return { value: plain(step.value) };
          }
          stage = "started";
          yield plain(step.value);
        }
      } finally {
        if (!done) {
          cut.abort(new HooksError(`$.${event}: the stream was let go`));
          try {
            await made.return(undefined);
          } catch {}
        }
        release();
      }
    }
    const run = (index, value) => {
      if (index === handlers.length) return hookStream(bottom(value));
      return hookStream(streamHook(handlers[index], event, value, (passed) => run(index + 1, passed), origin, loop));
    };
    async function* outer() {
      const chained = run(0, plain(e));
      let made;
      try {
        for (;;) {
          const step = await chained.next();
          if (step.done) {
            made = step.value;
            break;
          }
          yield step.value;
        }
      } finally {
        if (made === undefined) await chained.return(undefined).catch(() => {});
      }
      if (made.deny !== undefined) throw new HooksError(`${mod.name}: $.${event}${STREAM_STAGES[stage]}: ${made.deny}`);
      return made.value;
    }
    return hookStream(outer());
  }
  // `turn.step` (2.1.337 `bt`/`Tt` @345410298): the host raises it around a
  // loop's model request. Each hook is a generator whose `next(e)` is the
  // stream beneath it, held to the site's rules (`Wf`'s `Qe`, `pt`, `Ht`);
  // core is the request: `{ kind: "request", e }` starts it, `{ kind:
  // "next" }` reads its chunks and then its result (`ze`). What the chain
  // yields goes to the loop by `{ kind: "chunk" }`.
  async function* turnStepHook(handler, site, e, below, origin) {
    const { mod, reg } = handler;
    const event = site.event;
    const frame = { event, e, loop: undefined, isOpen: true, origin };
    const checker = site.chunkChecker();
    const seen = new WeakSet();
    let read;
    async function* tapped(stream) {
      for (;;) {
        const step = await stream.next();
        if (step.done) return step.value;
        if (isObject(step.value)) seen.add(step.value);
        checker.pulled(step.value);
        yield step.value;
      }
    }
    const next = Object.freeze(Object.assign((arg) => {
      if (!isObject(arg)) throw new HooksError(`${mod.name}: next() takes the event's argument: next(e) passes it on, next({ ...e, x }) rewrites it`);
      const passed = plain(site.restoreArgument(plain(arg), e));
      const problem = site.checkArgument(passed, e);
      if (problem !== undefined) throw new HooksError(`${mod.name}: next() passed an argument with ${problem}`);
      read = hookStream(tapped(below(passed)));
      return read;
    }, { event, origin, is: (pattern) => selects(pattern, event) }));
    let yielded = false;
    running.add(reg);
    try {
      try {
        const it = reg.hook(dollarIn(mod, frame), e, next);
        if (it === null || typeof it !== "object" || typeof it.next !== "function")
          throw new HooksError("returned no stream: a hook on a streaming event is an async generator, async function* ($, e, next) {}");
        let made;
        for (;;) {
          const step = await it.next();
          if (step === null || typeof step !== "object" || step.done === true) {
            made = step?.value;
            break;
          }
          const problem = checker.yielded(step.value, isObject(step.value) && seen.has(step.value));
          if (problem !== undefined) throw new HooksError(`yielded a chunk with ${problem}`);
          yielded = true;
          yield plain(step.value);
        }
        if (made === undefined) {
          const ended = read?.ended;
          if (ended !== undefined) return ended.value;
          throw new HooksError("returned no result (and read no next() stream to its end)");
        }
        const { settled, problem } = settleResult(site, made, e, read?.ended === undefined ? [] : [read.ended.value]);
        if (problem !== undefined) throw new HooksError(`returned ${problem}`);
        return settled;
      } catch (error) {
        if (yielded) throw error;
        failed({ error, handler, event, effect: SKIPPED, cause: {} });
        const beneath = read ?? hookStream(tapped(below(e)));
        for (;;) {
          const step = await beneath.next();
          if (step.done) return step.value;
          yield step.value;
        }
      }
    } finally {
      frame.isOpen = false;
      running.delete(reg);
    }
  }
  function stepChain(id, input, origin) {
    const site = siteOf("turn.step");
    const e = plain(input);
    const handlers = handlersFor("turn.step", e, running);
    async function* request(value) {
      await G.__core(id, { kind: "request", e: value });
      for (;;) {
        const step = await G.__core(id, { kind: "next" });
        if (step.done === true) return step.value;
        yield step.value;
      }
    }
    const run = (index, value) =>
      hookStream(index === handlers.length ? request(value) : turnStepHook(handlers[index], site, value, (passed) => run(index + 1, passed), origin));
    const read = async () => {
      const chained = run(0, e);
      for (;;) {
        const step = await chained.next();
        if (step.done) return step.value;
        await G.__core(id, { kind: "chunk", chunk: step.value });
      }
    };
    return read().catch((error) => {
      log(`hooks chain failed: ${errorFacts(error)}`, "error");
      throw error;
    });
  }
  // `Cn`: a plugin's noun on another module's `$`. A call whose second
  // argument is `{ signal }` alone hands that signal on and drops it.
  function callerNoun(mod, noun, entry, frame) {
    const out = Object.create(null);
    for (const method of entry.methods) {
      const isStream = entry.streams?.includes(method) === true;
      out[method] = (...given) => {
        const [e, options] = given;
        const withOptions = given.length === 2 && isPlain(options);
        const { signal, ...rest } = withOptions ? options : {};
        const onlySignal = withOptions && Object.keys(rest).length === 0;
        const call = { mod, frame, owner: entry.owner, noun, method, args: onlySignal ? [e] : given, signal: onlySignal ? signal : undefined };
        return isStream ? nounStream(call) : nounCall(call);
      };
    }
    return Object.freeze(out);
  }

  // ---- Loading a module (`Fdc`, `Nl`, `ai`, `eNi`) ---------------------------
  const isGenerator = (fn) => {
    const name = fn?.constructor?.name;
    return name === "AsyncGeneratorFunction" || name === "GeneratorFunction";
  };
  function formProblem(pattern, hook) {
    const streams = STREAMING.includes(pattern);
    const generator = isGenerator(hook);
    if (streams && !generator)
      return `takes an async generator, async function* ($, e, next) { ... }: ${pattern} streams, its hook yields the chunks and returns the result`;
    return !streams && generator && !isCustomEvent(pattern)
      ? `takes ($, e, next) => result, not an async generator: only a streaming event named as itself (${STREAMING.join(", ")}) takes the generator form`
      : undefined;
  }
  function registration(mod, reg) {
    const where = `${mod.name}: on("${reg.pattern}").catch()`;
    return Object.freeze({
      catch(fallback) {
        if (mod.told.includes(reg)) throw new HooksError(`${where} too late: .catch() goes on the same statement as its on()`);
        if (typeof fallback !== "function") throw new HooksError(`${where} takes a function, ($, e, next)`);
        const form = formProblem(reg.pattern, fallback) ?? (isGenerator(fallback) === isGenerator(reg.hook) ? undefined : "takes its hook's form: both async generators, or neither");
        if (form !== undefined) throw new HooksError(`${where} ${form}`);
        if (reg.catch !== undefined) throw new HooksError(`${where} called twice: a registration takes one .catch`);
        if (reg.pattern === "engine.create")
          throw new HooksError(`${where}: an engine.create hook has no budget and its failure fails the load; .catch does not apply`);
        reg.catch = fallback;
      },
    });
  }
  function makeOn(mod) {
    return function on(pattern, ...rest) {
      const [matcher, hook] = rest.length === 1 ? [undefined, rest[0]] : rest;
      if (mod.isRegistered && !mod.isStarting)
        throw new HooksError(`${mod.name}: on("${pattern}") after register() returned: on() is for register() and a running session.start hook`);
      const parsed = parsePattern(pattern);
      if (typeof parsed === "string") throw new HooksError(`${mod.name}: on(): ${parsed}`);
      if (mod.isStarting) {
        const early = ["engine.create", "plugin.register", "session.start"].find((name) => selects(pattern, name));
        if (early !== undefined) throw new HooksError(`${mod.name}: on("${pattern}") in a session.start hook: a hook on ${early} is for register()`);
      }
      if (typeof hook !== "function")
        throw new HooksError(`${mod.name}: on("${pattern}") takes (pattern, hook) or (pattern, matcher, hook); the hook must be a function`);
      const form = formProblem(pattern, hook);
      if (form !== undefined) throw new HooksError(`${mod.name}: on("${pattern}") ${form}`);
      const kept = matcher === undefined ? undefined : copyMatcher(matcher);
      if (kept !== undefined) {
        const where = `${mod.name}: on("${pattern}", matcher)`;
        if (!isPlain(kept)) throw new HooksError(`${where}: the matcher must be a plain object (a partial of e)`);
        checkMatcherValue(kept, where, "");
      }
      const many = kept !== undefined && !isGlob(pattern);
      if (!many && mod.once.has(pattern)) throw new HooksError(`${mod.name}: on("${pattern}") registered twice`);
      const reg = { pattern, hook, matcher: kept, catch: undefined };
      mod.registrations.push(reg);
      if (!many) mod.once.add(pattern);
      return registration(mod, reg);
    };
  }
  // `tNi`: at load, a pattern by name is an event of the engine's or one
  // spelled as a plugin noun's (`<noun>.<method>`); the fold's table checks
  // the rest when `$` is built (`checkBuilt`).
  function checkLoaded(mod) {
    for (const { pattern } of mod.registrations) {
      if (isGlob(pattern) || (pattern.startsWith("!") ? pattern.slice(1) : pattern).startsWith("__proto__.")) continue;
      if (!EVENTS.includes(pattern) && !isCustomEvent(pattern)) throw new HooksError(`${mod.name}: registered "${pattern}", which is not an event`);
    }
  }
  async function load({ name, root, tier, environmentId, entry, options, pluginId, isOfficial }, exports) {
    const register = typeof exports === "object" && exports !== null ? exports.register : undefined;
    if (typeof register !== "function") throw new HooksError(`${name}: ${entry} exports no register(on, options) function`);
    const mod = {
      name, root, tier, environmentId,
      registrations: [], once: new Set(), told: [],
      isRegistered: false, isStarting: false, isLoaded: false,
      // `O$` (@329783737): the origin on the module's own `$` calls names
      // its installed id, and marks an official plugin.
      origin: Object.freeze({
        plugin: name, tier,
        ...(typeof pluginId === "string" && { pluginId }),
        ...(isOfficial === true && { isOfficial: true }),
      }),
    };
    // Core's nouns; the module's `$` is built from the fold's table, and the
    // module hears nothing until it is (`build`).
    mod.core = makeDollar(mod);
    mod.dollar = mod.core;
    mod.provides = new Map();
    mod.cuts = new Set();
    await register(makeOn(mod), plain(options ?? {}));
    mod.isRegistered = true;
    mod.told = [...mod.registrations];
    checkLoaded(mod);
    mods.push(mod);
    return mod.registrations.map((reg) => reg.pattern);
  }

  // `KC` (2.1.337 @333888600): a plugin being seated, judged by the loaded
  // hooks `only` names. What `plugin.register` answered, with the provides
  // the arguments its hooks raised narrowed it to (`my`), the first hook
  // whose pass left a module out (`carry`), the hook whose answer refused
  // (`UC`, read from the run's trace) and the hooks that heard it. Core
  // admits (`py`).
  function judge(input, origin, only) {
    const e = plain(input);
    let provides = e.provides;
    let modulesBy;
    let trace = NO_TRACE;
    const judges = handlersFor("plugin.register", e, running, only).map(({ mod }) => mod.name);
    const site = {
      raiseArgument: (passed) => {
        provides = narrowedTo(provides, passed.provides);
        return passed;
      },
      carry: (made, passed, received, handler) => {
        if (passed.provides.modules.length < received.provides.modules.length) modulesBy ??= handler.mod.name;
        return made;
      },
    };
    const traced = { site, trace: (entries) => { trace = entries; } };
    return chain("plugin.register", e, () => ({ allow: true }), origin, only, undefined, traced).then((answer) => {
      const refuses = (entry) => entry.plugin !== ENGINE_ORIGIN.plugin && (entry.outcome === "returned" || entry.outcome === "caught") && isObject(entry.returned) && entry.returned.refuse === answer.refuse;
      const refused = isObject(answer) && answer.refuse !== undefined ? [...trace].reverse().find(refuses) : undefined;
      return { answer, provides, judges, ...(modulesBy !== undefined && { modulesBy }), ...(refused !== undefined && { by: refused.plugin }) };
    });
  }

  // ---- Sites only a host's own raise has ------------------------------------
  // `lRo` (2.1.337 @339227211): the session's own request (`PBt`) answers
  // `{ value: { status, headers, text } }`, a status 200 to 599 and headers
  // a fetch can send back (`dRo`, `tRo`), or `{ deny }` (`wYe`).
  const HEADER_NAME = /^[!#$%&'*+.^_`|~0-9A-Za-z-]+$/;
  const isHeaders = (headers) => isObject(headers) && Object.entries(headers).every(([name, value]) => HEADER_NAME.test(name) && !/[\0\r\n]/.test(String(value)));
  const isResponse = ({ value }) => isObject(value) && Number.isInteger(value.status) && value.status >= 200 && value.status <= 599 && typeof value.text === "string" && isHeaders(value.headers);
  const RESPONSE_SHAPE = "{ value: { status, headers, text } }";
  const HOST_SITES = {
    "http.fetch": {
      check: resultObject((result) => {
        if (result.deny === undefined) return isResponse(result) ? undefined : `neither ${RESPONSE_SHAPE} nor { deny }`;
        if (typeof result.deny !== "string") return "a deny that is not a string";
        return isResponse(result) ? `a deny beside ${RESPONSE_SHAPE}` : undefined;
      }),
    },
  };

  // ---- What the worker calls ------------------------------------------------
  G.__engine = Object.freeze({
    load,
    // The modules just loaded fold `engine.create` and get their `$`:
    // `{ built, failed: [{ plugin, stage, reason }], interfaces }`.
    build,
    // AbovePrompt is asked of its list too (`MNa`): a hook there alone
    // draws over no rows.
    hooks: (event, input, only) => {
      const e = plain(input ?? {});
      const hears = (value) => handlersFor(event, value, undefined, only ?? undefined).length > 0;
      if (hears(e)) return true;
      if (!isObject(e) || !isPromptSite(event, e)) return false;
      return hears(listInput(e, [])) || (e.component === "BesidePrompt" && mods.some((mod) => mod.isLoaded && hears({ ...e, plugin: mod.name })));
    },
    // An environment unloaded (`By(e, { type: "unload" })`): its hooks hear
    // nothing more, its timers stop, and its nouns leave the table.
    unload: (name) => {
      const mod = mods.find((other) => other.name === name);
      if (mod === undefined) return false;
      const wasLoaded = mod.isLoaded;
      dropModule(mod);
      return wasLoaded;
    },
    // `Mzt`: the loaded plugins that registered on the event, by name.
    hooked: (event) => mods.filter((mod) => mod.isLoaded && mod.registrations.some((reg) => hears(reg.pattern, event, false))).map((mod) => mod.name),
    dispatch(id, event, input, plugin, only) {
      // A host core raising an event as the plugin whose call it serves
      // (`Uv`'s `caller`) dispatches with that plugin's origin; given as
      // `{ plugin, isByPerson }`, a person caused it (`O$`'s third argument,
      // 2.1.337 @329783576: a consented `$.prompt.submit`, `Kyc`).
      const by = isObject(plugin) ? plugin : { plugin };
      const caller = by.plugin === undefined ? undefined : mods.find((mod) => mod.name === by.plugin);
      const origin =
        caller === undefined
          ? Object.freeze({ plugin: "engine", tier: "core" })
          : by.isByPerson === true
            ? Object.freeze({ ...caller.origin, isByPerson: true })
            : caller.origin;
      if (event === "turn.step") return stepChain(id, input, origin);
      if (event === "plugin.register") return judge(input, origin, only ?? undefined);
      // The engine's own cores (`PNi`): `session.start` and `turn.start`
      // answer what they carry; `turn.complete` the turn's answer as its text;
      // `ui.press`, `ui.input` and `ui.select` run the element's closure.
      // A closure runs where the person's input began (`personDepth`); what
      // it throws or rejects is told to the debug log.
      const runHeld = (held, value, what) => {
        personDepth += 1;
        let ran;
        try {
          ran = held.run(plain(value));
        } catch (error) {
          personDepth -= 1;
          log(`${value.plugin}: the ${what} of ${value.element} threw ${thrownText(error)}`, "error");
          return;
        }
        Promise.resolve(ran)
          .catch((error) => log(`${value.plugin}: the ${what} of ${value.element} rejected: ${thrownText(error)}`, "error"))
          .finally(() => {
            personDepth -= 1;
          });
      };
      // `tf` (2.1.337 @334022700): a field's input reaches its hooks only
      // where the field is held and takes the value; its core runs the
      // field held then and answers `{ element, value }`.
      let field;
      if (event === "ui.input" || event === "ui.select") {
        const tag = event === "ui.input" ? "Input" : "Select";
        field = isObject(input) ? drawings.get(`${input.component}\u0000${input.requestId}`)?.get(`${input.plugin}\u0000${input.element}`) : undefined;
        if (field?.type !== tag) {
          log(`${event}: no ${tag} of ${input?.plugin} is held under the key ${input?.element}; nothing ran`);
          return Promise.resolve(undefined);
        }
        if (tag === "Select" && !field.options.includes(input.value)) {
          log(`ui.select: the Select ${input.plugin}/${input.element} does not take that value; nothing ran`);
          return Promise.resolve(undefined);
        }
      }
      const fieldCore = (value) => {
        runHeld(field, value, event === "ui.input" ? `${value.kind} of the input` : "selection");
        return { element: value.element, value: value.value };
      };
      const CORES = {
        "session.start": (value) => ({ cwd: value.cwd }),
        "session.end": (value) => ({ sessionId: value.sessionId }),
        "session.state": (value) => ({ status: value.status }),
        "session.stop": (value) => ({ isTurnRunning: value.isTurnRunning }),
        "session.measure": (value) => ({ changed: value.changed }),
        "turn.start": (value) => value,
        "turn.complete": (value) => ({ text: value.answer }),
        "ui.press": (value) => {
          const held = drawings.get(`${value.component}\u0000${value.requestId}`)?.get(`${value.plugin}\u0000${value.element}`);
          // `LJo` (@334024900): a press reaches a Button (or a Markdown's link).
          if (held === undefined || held.type !== (value.link === undefined ? "Button" : "Markdown"))
            throw new HooksError(`ui.press: ${value.plugin} drew no ${value.element} at ${value.component} ${value.requestId}`);
          runHeld(held, value, "press");
          return { element: value.element };
        },
        "ui.input": fieldCore,
        "ui.select": fieldCore,
      };
      const core = CORES[event] ?? ((value) => G.__core(id, value));
      const held = only ?? undefined;
      for (const mod of mods) mod.isStarting = event === "session.start" && (held === undefined || held.includes(mod.name));
      const person = PERSON_EVENTS.includes(event);
      if (person) {
        personDepth += 1;
        personSeq += 1;
      }
      const site = isObject(input) && held === undefined && isPromptSite(event, input);
      const hostSite = HOST_SITES[event] === undefined ? undefined : { site: HOST_SITES[event] };
      const made = (site ? drawPromptSite(plain(input), origin) : chain(event, input, core, origin, held, undefined, hostSite)).finally(() => {
        for (const mod of mods) mod.isStarting = false;
        if (person) personDepth -= 1;
      });
      // The closures a drawing holds stay here; the tree crosses as data.
      return event === "ui.render" ? made.then((tree) => (keepPresses(input, tree), tree)) : made;
    },
  });
})(globalThis);
