// The runtime the generated type actions run on. The bundle's own runtime
// (axios, Node timers, the session store) is replaced by what the host
// (`src/tools/artifact_types.rs`) answers through `__hostCall(name, args)`.
// `N()`: the session whose host the per-host caches key on; its `root`
// keys the per-session stores (`Re.of`) and lives as long as the process.
// Its write stash (`writePermissionStash`) holds what a check resolved for
// the call's saves; this build's checks stash nothing, so each save
// resolves afresh.
var __session = { host: {}, root: { livesWithProcess: true }, writePermissionStash: { stash: () => {}, consume: () => undefined } };
var __in = null;
// `f(fn)`: a value computed on first use and kept.
function __lazy(fn) {
  let done = false;
  let value;
  return () => {
    if (!done) {
      value = fn();
      done = true;
    }
    return value;
  };
}
function __hostCall(name, args) {
  return JSON.parse(__host_call(name, JSON.stringify(args === undefined ? null : args)));
}
// boa has no WHATWG URL; the reached code only resolves a path against the
// claude.ai origin and reads absolute https URLs' parts.
var URL = globalThis.URL ?? class URL {
  constructor(input, base) {
    let text = String(input);
    if (!/^[A-Za-z][A-Za-z0-9+.-]*:/.test(text)) {
      if (base === undefined) throw new TypeError("Invalid URL");
      const origin = new URL(base);
      text = text.startsWith("/") ? origin.origin + text : origin.origin + origin.pathname.replace(/[^/]*$/, "") + text;
    }
    const m = /^([A-Za-z][A-Za-z0-9+.-]*:)\/\/(?:([^:@/?#]*)(?::([^@/?#]*))?@)?([^:/?#]*)(?::(\d*))?([^?#]*)(\?[^#]*)?(#.*)?$/.exec(text);
    if (m === null || m[4] === "") throw new TypeError("Invalid URL");
    this.protocol = m[1].toLowerCase();
    this.username = m[2] ?? "";
    this.password = m[3] ?? "";
    this.hostname = m[4].toLowerCase();
    const port = m[5] ?? "";
    this.port = (this.protocol === "https:" && port === "443") || (this.protocol === "http:" && port === "80") ? "" : port;
    this.host = this.port === "" ? this.hostname : this.hostname + ":" + this.port;
    this.pathname = m[6] === "" ? "/" : m[6];
    this.search = m[7] === undefined || m[7] === "?" ? "" : m[7];
    this.hash = m[8] === undefined || m[8] === "#" ? "" : m[8];
    this.origin = this.protocol + "//" + this.host;
  }
  get href() {
    const auth = this.username === "" && this.password === "" ? "" : this.username + (this.password === "" ? "" : ":" + this.password) + "@";
    return this.protocol + "//" + auth + this.host + this.pathname + this.search + this.hash;
  }
  toString() {
    return this.href;
  }
};
// A call is never cancelled from inside the runtime: the host stops waiting
// for the whole action instead.
var AbortController = globalThis.AbortController ?? class AbortController {
  constructor() {
    this.signal = { aborted: false, reason: undefined, addEventListener() {}, removeEventListener() {} };
  }
  abort(reason) {
    this.signal.aborted = true;
    this.signal.reason = reason;
  }
};
var __never = new AbortController();
// `G(ms, signal)`: the host sleeps.
function __sleep(ms) {
  __hostCall("sleep", { ms: Math.max(0, Math.floor(Number(ms) || 0)) });
  return Promise.resolve();
}
// `S(name, fallback)`: the cached rollout value, else the fallback.
function __flag(name, fallback) {
  const answer = __hostCall("flag", { name, fallback: fallback === undefined ? null : fallback });
  return answer === null ? fallback : answer;
}
// `r`: the typed environment reader.
var __env = new Proxy({}, {
  get(_, name) {
    if (typeof name !== "string") return undefined;
    const answer = __hostCall("env", { name });
    return answer === null ? undefined : answer;
  },
});
// `Lg`: the frame API client. Each request is the host's; an answer has the
// shape the client resolves with, and a transport failure throws.
function __request(method, path, body, opts) {
  const answer = __hostCall("request", {
    method,
    path,
    // A byte body (an asset upload) travels as base64 for the host to send raw.
    ...(body !== undefined && { body: body instanceof Uint8Array ? { __bytes: __base64Encode(body) } : body }),
    ...(opts?.headers !== undefined && { headers: opts.headers }),
    ...(opts?.timeout !== undefined && { timeout: opts.timeout }),
    ...(opts?.maxContentLength !== undefined && { maxContentLength: opts.maxContentLength }),
  });
  if (answer.threw !== undefined) throw new Error(answer.threw);
  return Promise.resolve(answer);
}
// `tn`, the HTTP client the asset routes call directly, answers through the
// same host: `delete` takes a body only when given three arguments.
var __tn = {
  get: (path, opts) => __request("GET", path, undefined, opts),
  post: (path, body, opts) => __request("POST", path, body, opts),
  patch: (path, body, opts) => __request("PATCH", path, body, opts),
  delete: (path, a, b) => (b === undefined ? __request("DELETE", path, undefined, a) : __request("DELETE", path, a, b)),
};
// With no cloud-session relay every routing mode (\`x\`'s \`Fe\`: no relay
// family) sends the request directly.
var __Lg = {
  get: (path, opts) => __request("GET", path, undefined, opts),
  post: (path, body, opts) => __request("POST", path, body, opts),
  postRelayOnly: (path, body, opts) => __request("POST", path, body, opts),
  postRelayStrict: (path, body, opts) => __request("POST", path, body, opts),
  getRelayStrict: (path, opts) => __request("GET", path, undefined, opts),
  getRelayOnly: (path, opts) => __request("GET", path, undefined, opts),
  postRelayBound: (path, body, opts) => __request("POST", path, body, opts),
  getRelayBound: (path, opts) => __request("GET", path, undefined, opts),
  patchRelayOnly: (path, body, opts) => __request("PATCH", path, body, opts),
  deleteRelayOnly: (path, opts) => __request("DELETE", path, undefined, opts),
};
var __host = {
  safeFlag: (name, safe) => __hostCall("safeFlag", { name, safe }),
  hide: (text, mode) => __hostCall("hide", { text, mode }),
  readFile: (target, file) => Promise.resolve(__hostCall("readFile", { slug: target.slug, env: target.env, file })),
  ruled: (rules, pipelineRan) => __hostCall("ruled", { rules, pipelineRan }),
  ruleFor: (input, behavior) => __hostCall("ruleFor", { input, behavior }),
  designSystemReadme: (url, source) => Promise.resolve(__hostCall("designSystemReadme", { url, source })),
  designBody: (model, id) => Promise.resolve(__hostCall("designBody", { model: model ?? null, id: id ?? null })),
  rememberedDesignBody: (id) => __hostCall("rememberedDesignBody", { id: id ?? null }) ?? undefined,
  policyAllowed: (key) => __hostCall("policyAllowed", { key }),
  created: (created, title) => __hostCall("created", { created, title: title ?? null }),
  opened: (created, when) => __hostCall("opened", { created, when }),
};
// The tool-use context the branches read (`n`). The registries are the
// session's (\`YRn()\`, made once); this build runs no background tasks, so
// the task registry is empty. The permission context (\`Y(n)\`) is the
// context itself: the session's mode and whether anyone can answer a prompt.
var __registries = null;
var __tasks = { all: () => ({}), get: () => undefined, update: () => {}, set: () => {} };
function __context(req) {
  __registries ??= c1667_YRn();
  return {
    abortController: new AbortController(),
    credentials: undefined,
    toolUseId: req.toolUseId,
    agentId: req.agentId,
    agentContext: undefined,
    messages: req.messages ?? [],
    sameTurnToolUses: [],
    options: { tools: [], isNonInteractiveSession: req.nonInteractive === true },
    modelFacts: { model: req.model },
    mode: req.mode ?? "default",
    shouldAvoidPermissionPrompts: req.canPrompt !== true,
    isBypassPermissionsModeAvailable: req.bypassAvailable === true,
    session: __session,
    storageV5: undefined,
    artifactRegistries: __registries,
    taskRegistry: __tasks,
    getAppState: () => ({ frameUrls: {} }),
    setAppState: () => {},
    setArtifactReadVersion: (slug, ver) => __hostCall("readVersion", { slug, ver: ver ?? null }),
    setArtifactContractTarget: () => {},
  };
}
// `crypto.createHash(alg)`: the host digests what was fed in.
function __createHash(alg) {
  const parts = [];
  return {
    update(data) {
      parts.push(typeof data === "string" ? data : __utf8Decode(data));
      return this;
    },
    digest(encoding) {
      return __hostCall("hash", { alg, text: parts.join(""), encoding: encoding ?? "hex" });
    },
  };
}
// UTF-8 for the text the bundle's Node runtime would encode and decode.
function __utf8Encode(text) {
  const out = [];
  for (const ch of String(text)) {
    let c = ch.codePointAt(0);
    if (c >= 0xd800 && c <= 0xdfff) c = 0xfffd;
    if (c < 0x80) out.push(c);
    else if (c < 0x800) out.push(0xc0 | (c >> 6), 0x80 | (c & 63));
    else if (c < 0x10000) out.push(0xe0 | (c >> 12), 0x80 | ((c >> 6) & 63), 0x80 | (c & 63));
    else out.push(0xf0 | (c >> 18), 0x80 | ((c >> 12) & 63), 0x80 | ((c >> 6) & 63), 0x80 | (c & 63));
  }
  return new Uint8Array(out);
}
function __utf8Decode(bytes) {
  const b = bytes instanceof ArrayBuffer ? new Uint8Array(bytes) : bytes;
  const parts = [];
  let points = [];
  const push = (cp) => {
    points.push(cp);
    if (points.length === 4096) {
      parts.push(String.fromCodePoint(...points));
      points = [];
    }
  };
  for (let i = 0; i < b.length; ) {
    const c = b[i];
    let need;
    let cp;
    if (c < 0x80) { push(c); i++; continue; }
    if (c >= 0xc2 && c < 0xe0) { need = 1; cp = c & 0x1f; }
    else if (c >= 0xe0 && c < 0xf0) { need = 2; cp = c & 0x0f; }
    else if (c >= 0xf0 && c < 0xf5) { need = 3; cp = c & 0x07; }
    else { push(0xfffd); i++; continue; }
    const low = c === 0xe0 ? 0xa0 : c === 0xf0 ? 0x90 : 0x80;
    const high = c === 0xed ? 0x9f : c === 0xf4 ? 0x8f : 0xbf;
    let k = 1;
    for (; k <= need; k++) {
      const n = b[i + k];
      if (n === undefined || n < (k === 1 ? low : 0x80) || n > (k === 1 ? high : 0xbf)) break;
      cp = (cp << 6) | (n & 63);
    }
    if (k <= need) {
      push(0xfffd);
      i += k;
      continue;
    }
    push(cp);
    i += need + 1;
  }
  parts.push(String.fromCodePoint(...points));
  return parts.join("");
}
var TextEncoder = globalThis.TextEncoder ?? class TextEncoder {
  encode(text) { return __utf8Encode(text ?? ""); }
};
var TextDecoder = globalThis.TextDecoder ?? class TextDecoder {
  decode(bytes) { return bytes === undefined ? "" : __utf8Decode(ArrayBuffer.isView(bytes) ? new Uint8Array(bytes.buffer, bytes.byteOffset, bytes.byteLength) : bytes); }
};
var __B64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
function __base64Decode(text) {
  const clean = String(text).replace(/[^A-Za-z0-9+/]/g, "");
  const out = new Uint8Array(Math.floor((clean.length * 3) / 4));
  let bits = 0, value = 0, at = 0;
  for (const ch of clean) {
    value = (value << 6) | __B64.indexOf(ch);
    bits += 6;
    if (bits >= 8) { bits -= 8; out[at++] = (value >> bits) & 255; }
  }
  return out.subarray(0, at);
}
function __base64Encode(bytes) {
  let out = "";
  for (let i = 0; i < bytes.length; i += 3) {
    const n = (bytes[i] << 16) | ((bytes[i + 1] ?? 0) << 8) | (bytes[i + 2] ?? 0);
    out += __B64[(n >> 18) & 63] + __B64[(n >> 12) & 63] + (i + 1 < bytes.length ? __B64[(n >> 6) & 63] : "=") + (i + 2 < bytes.length ? __B64[n & 63] : "=");
  }
  return out;
}
// `Buffer`: the part of Node's the reached code uses.
var Buffer = globalThis.Buffer ?? class Buffer extends Uint8Array {
  static from(value, encoding) {
    if (typeof value === "string") return new Buffer(encoding === "base64" ? __base64Decode(value) : __utf8Encode(value));
    if (value instanceof ArrayBuffer) return new Buffer(new Uint8Array(value));
    if (ArrayBuffer.isView(value)) return new Buffer(new Uint8Array(value.buffer, value.byteOffset, value.byteLength));
    return new Buffer(Array.from(value ?? []));
  }
  static byteLength(value) {
    return typeof value === "string" ? __utf8Encode(value).length : value.byteLength;
  }
  static isBuffer(value) { return value instanceof Buffer; }
  static isView(value) { return ArrayBuffer.isView(value); }
  static concat(list) {
    const total = list.reduce((sum, part) => sum + part.length, 0);
    const out = new Buffer(total);
    let at = 0;
    for (const part of list) { out.set(part, at); at += part.length; }
    return out;
  }
  toString(encoding, start, end) {
    const bytes = this.subarray(start ?? 0, end ?? this.length);
    if (encoding === "base64") return __base64Encode(bytes);
    if (encoding === "hex") return Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
    return __utf8Decode(bytes);
  }
};
var performance = globalThis.performance ?? { now: () => Date.now() };
var AbortSignal = globalThis.AbortSignal ?? {
  any: () => new AbortController().signal,
  timeout: () => new AbortController().signal,
  abort: (reason) => { const c = new AbortController(); c.abort(reason); return c.signal; },
};
// Timers run when the action is otherwise waiting: the host drains jobs,
// then `__runTimer()` fires the earliest one after sleeping until it is due.
var __timers = [];
var __timerSeq = 0;
function setTimeout(fn, ms, ...args) {
  const id = ++__timerSeq;
  __timers.push({ id, at: Date.now() + Math.max(0, Number(ms) || 0), fn: () => fn(...args) });
  return { id, unref() { return this; }, ref() { return this; }, [Symbol.toPrimitive]: () => id };
}
function clearTimeout(handle) {
  const id = typeof handle === "object" && handle !== null ? handle.id : handle;
  __timers = __timers.filter((timer) => timer.id !== id);
}
var queueMicrotask = globalThis.queueMicrotask ?? ((fn) => { Promise.resolve().then(fn); });
globalThis.__runTimer = function () {
  if (__timers.length === 0) return false;
  __timers.sort((a, b) => a.at - b.at);
  const timer = __timers.shift();
  const wait = timer.at - Date.now();
  if (wait > 0) __hostCall("sleep", { ms: wait });
  timer.fn();
  return true;
};
// `Pc.get`: a GET to an artifact's own host, answered like axios.
var __Pc = {
  get(url, opts) {
    const answer = __hostCall("contentGet", { url, ...(opts?.timeout !== undefined && { timeout: opts.timeout }), ...(opts?.maxContentLength !== undefined && { maxContentLength: opts.maxContentLength }), ...(opts?.headers !== undefined && { headers: opts.headers }) });
    if (answer.threw !== undefined) return Promise.reject(Object.assign(new Error(answer.threw), answer.code === undefined ? {} : { code: answer.code }));
    const bytes = __base64Decode(answer.body64 ?? "");
    const data = opts?.responseType === "arraybuffer" ? bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength) : __utf8Decode(bytes);
    return Promise.resolve({ status: answer.status, headers: answer.headers ?? {}, data });
  },
};
// `fs` and `fs/promises`: each operation is the host's, on the clone's own
// file access; an error carries Node's `code`. Open files are host handles.
function __fsCall(op, args) {
  const answer = __hostCall("fs", { op, ...args });
  if (answer !== null && typeof answer === "object" && answer.error !== undefined)
    throw Object.assign(new Error(answer.error.message), { code: answer.error.code, syscall: op, ...(args.path !== undefined && { path: args.path }) });
  return answer;
}
function __statOf(s, opts) {
  if (s === null) return undefined;
  const big = opts?.bigint === true;
  const num = (v) => (big ? BigInt(v) : Number(v));
  return {
    dev: num(s.dev),
    ino: num(s.ino),
    mode: num(s.mode),
    nlink: num(s.nlink),
    uid: num(s.uid),
    gid: num(s.gid),
    size: num(s.size),
    mtimeMs: num(s.mtimeMs),
    ctimeMs: num(s.ctimeMs),
    birthtimeMs: num(s.birthtimeMs),
    mtime: new Date(Number(s.mtimeMs)),
    isFile: () => s.kind === "file",
    isDirectory: () => s.kind === "dir",
    isSymbolicLink: () => s.kind === "symlink",
    isFIFO: () => s.kind === "fifo",
    isSocket: () => s.kind === "socket",
    isBlockDevice: () => s.kind === "block",
    isCharacterDevice: () => s.kind === "char",
  };
}
// The open flags by name; the host maps each to its platform's bit.
var __O = { O_RDONLY: 0, O_WRONLY: 1, O_RDWR: 2, O_NONBLOCK: 4, O_APPEND: 8, O_NOFOLLOW: 0x100, O_CREAT: 0x200, O_TRUNC: 0x400, O_EXCL: 0x800, O_CLOEXEC: 0x1000000, O_DIRECTORY: 0x100000, O_NOCTTY: 0x20000, O_SYNC: 0x80 };
function __flagsOf(flags) {
  if (typeof flags === "number") return flags;
  switch (flags ?? "r") {
    case "r": return __O.O_RDONLY;
    case "r+": return __O.O_RDWR;
    case "w": return __O.O_WRONLY | __O.O_CREAT | __O.O_TRUNC;
    case "wx": return __O.O_WRONLY | __O.O_CREAT | __O.O_TRUNC | __O.O_EXCL;
    case "w+": return __O.O_RDWR | __O.O_CREAT | __O.O_TRUNC;
    case "wx+": return __O.O_RDWR | __O.O_CREAT | __O.O_TRUNC | __O.O_EXCL;
    case "a": return __O.O_WRONLY | __O.O_CREAT | __O.O_APPEND;
    case "ax": return __O.O_WRONLY | __O.O_CREAT | __O.O_APPEND | __O.O_EXCL;
    default: throw Object.assign(new Error(`Invalid flags ${flags}`), { code: "ERR_INVALID_ARG_VALUE" });
  }
}
function __bytesOf(data, encoding) {
  if (typeof data === "string") return encoding === "base64" ? __base64Decode(data) : __utf8Encode(data);
  if (data instanceof ArrayBuffer) return new Uint8Array(data);
  return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
}
function __readFd(fd, buffer, offset, length, position) {
  const got = __base64Decode(__fsCall("readFd", { fd, length, position: position ?? null }));
  buffer.set(got, offset ?? 0);
  return got.length;
}
var __fs = {
  constants: { ...__O, F_OK: 0, R_OK: 4, W_OK: 2, X_OK: 1 },
  lstatSync: (path, opts) => __statOf(__fsCall("lstat", { path: String(path), missingOk: opts?.throwIfNoEntry === false }), opts),
  statSync: (path, opts) => __statOf(__fsCall("stat", { path: String(path), missingOk: opts?.throwIfNoEntry === false }), opts),
  fstatSync: (fd, opts) => __statOf(__fsCall("fstat", { fd }), opts),
  existsSync: (path) => __fsCall("lstat", { path: String(path), missingOk: true }) !== null,
  realpathSync: (path) => __fsCall("realpath", { path: String(path) }),
  readlinkSync: (path) => __fsCall("readlink", { path: String(path) }),
  readdirSync: (path) => __fsCall("readdir", { path: String(path) }),
  readFileSync: (path, opts) => {
    const bytes = __base64Decode(__fsCall("readFile", { path: String(path) }));
    const encoding = typeof opts === "string" ? opts : opts?.encoding;
    return encoding === undefined || encoding === null ? Buffer.from(bytes) : __utf8Decode(bytes);
  },
  openSync: (path, flags, mode) => __fsCall("open", { path: String(path), flags: __flagsOf(flags), mode: mode ?? 0o666 }),
  closeSync: (fd) => void __fsCall("close", { fd }),
  readSync: (fd, buffer, offset, length, position) => __readFd(fd, buffer, offset, length, position),
  writeSync: (fd, data, offset, length, position) => {
    const bytes = typeof data === "string" ? __utf8Encode(data) : __bytesOf(data).subarray(offset ?? 0, (offset ?? 0) + (length ?? data.byteLength - (offset ?? 0)));
    return __fsCall("writeFd", { fd, data: __base64Encode(bytes), position: typeof position === "number" ? position : null });
  },
  fsyncSync: (fd) => void __fsCall("fsync", { fd }),
  read: (fd, buffer, offset, length, position, callback) => {
    try {
      const n = __readFd(fd, buffer, offset, length, position);
      queueMicrotask(() => callback(null, n, buffer));
    } catch (error) {
      queueMicrotask(() => callback(error));
    }
  },
};
__fs.realpathSync.native = __fs.realpathSync;
__fs.read.__promisified = (fd, buffer, offset, length, position) => Promise.resolve().then(() => ({ bytesRead: __readFd(fd, buffer, offset, length, position), buffer }));
var __fsp = {
  constants: __fs.constants,
  lstat: async (path, opts) => __fs.lstatSync(path, opts),
  stat: async (path, opts) => __fs.statSync(path, opts),
  realpath: async (path) => __fs.realpathSync(path),
  readlink: async (path) => __fs.readlinkSync(path),
  readdir: async (path) => __fs.readdirSync(path),
  readFile: async (path, opts) => __fs.readFileSync(path, opts),
  writeFile: async (path, data, opts) => {
    const o = typeof opts === "string" ? { encoding: opts } : (opts ?? {});
    __fsCall("writeFile", { path: String(path), data: __base64Encode(__bytesOf(data, o.encoding)), flags: __flagsOf(o.flag ?? "w"), mode: o.mode ?? 0o666 });
  },
  rename: async (from, to) => void __fsCall("rename", { path: String(from), to: String(to) }),
  unlink: async (path) => void __fsCall("unlink", { path: String(path) }),
  rm: async (path, opts) => void __fsCall("rm", { path: String(path), recursive: opts?.recursive === true, force: opts?.force === true }),
  access: async (path) => void __fsCall("lstat", { path: String(path), missingOk: false }),
  appendFile: async (path, data, opts) => {
    const o = typeof opts === "string" ? { encoding: opts } : (opts ?? {});
    __fsCall("writeFile", { path: String(path), data: __base64Encode(__bytesOf(data, o.encoding)), flags: __flagsOf(o.flag ?? "a"), mode: o.mode ?? 0o666 });
  },
  copyFile: async (from, to, mode) => void __fsCall("copyFile", { path: String(from), to: String(to), exclusive: ((mode ?? 0) & 1) === 1 }),
  link: async (from, to) => void __fsCall("link", { path: String(from), to: String(to) }),
  rmdir: async (path) => void __fsCall("rmdir", { path: String(path) }),
  open: async (path, flags, mode) => {
    const fd = __fs.openSync(path, flags, mode);
    return {
      fd,
      stat: async (opts) => __fs.fstatSync(fd, opts),
      read: async (buffer, offset, length, position) => ({ bytesRead: __readFd(fd, buffer, offset, length, position), buffer }),
      readFile: async (opts) => {
        const bytes = __base64Decode(__fsCall("readFd", { fd, length: null, position: null }));
        const encoding = typeof opts === "string" ? opts : opts?.encoding;
        return encoding === undefined || encoding === null ? Buffer.from(bytes) : __utf8Decode(bytes);
      },
      write: async (data, offset, length, position) => ({ bytesWritten: __fs.writeSync(fd, data, offset, length, position) }),
      writeFile: async (data, opts) => void __fs.writeSync(fd, typeof data === "string" ? data : data, 0, undefined, null),
      sync: async () => __fs.fsyncSync(fd),
      datasync: async () => __fs.fsyncSync(fd),
      close: async () => __fs.closeSync(fd),
    };
  },
  mkdir: async (path, opts) => __fsCall("mkdir", { path: String(path), recursive: opts?.recursive === true, mode: opts?.mode ?? 0o777 }) ?? undefined,
};
// `util.promisify`: a function's own promisified form when it names one.
function __promisify(fn) {
  if (typeof fn.__promisified === "function") return fn.__promisified;
  return (...args) => new Promise((resolve, reject) => fn(...args, (error, value) => (error ? reject(error) : resolve(value))));
}
// `sy`: a write target's folder, pinned. The host resolves the folder (and
// creates it when asked); every write then goes by path through \`fs\`.
async function __pinWriteTarget(target, approved, opts) {
  const pinned = __hostCall("pinDir", { path: target, approved, createParents: opts?.createParents === true });
  if (pinned.refused !== undefined) throw Object.assign(new Error(pinned.refused.message), { code: pinned.refused.code });
  const recheck = async () => {
    const again = __hostCall("pinDir", { path: target, approved, createParents: false });
    if (again.refused !== undefined || again.canonicalPath !== pinned.canonicalPath)
      throw Object.assign(new Error(again.refused?.message ?? `${target} moved`), { code: again.refused?.code });
  };
  return { ioPath: pinned.ioPath, canonicalPath: pinned.canonicalPath, recheckBeforeWrite: recheck, readExisting: async () => [], close: async () => {} };
}
// `ge`, the live subscriber: the slug and the stop latch this runtime holds
// are checked here, the arm itself is the host's
// (`src/tools/artifact_watch.rs`), named by how it was asked for (`In`).
async function __liveSubscribe(live, s) {
  if (!/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(s.slug)) return { outcome: "skipped", reason: "invalid_slug" };
  live.armOutcomes?.delete(s.slug);
  const latches = __state.durable.stopLatches;
  const approved = s.userResumeWiring === true ? s.approvedRelatchGen : undefined;
  const latched = latches.isStopped(s.slug) && (approved === undefined || latches.latchGeneration(s.slug) !== approved);
  const armedVia = s.userResumeWiring === true ? "resume" : s.explicit === true ? "watch" : s.sessionResume === true ? "session_resume" : s.mcpWrite === true ? "mcp_write" : s.seedKnownVerFromBoot === true ? "attach" : "publish";
  return __hostCall("liveSubscribe", { slug: s.slug, url: s.url, explicit: s.explicit === true, armedVia, stopLatched: latched, announce: s.announceArmlessEnd === true && s.machineArm !== true });
}
// `path`: Node's POSIX path module; relative paths resolve against the call's
// working directory.
function __normalizeString(path, allowAbove) {
  let res = "";
  let lastSegmentLength = 0;
  let lastSlash = -1;
  let dots = 0;
  let code = 0;
  for (let i = 0; i <= path.length; ++i) {
    if (i < path.length) code = path.charCodeAt(i);
    else if (code === 47) break;
    else code = 47;
    if (code === 47) {
      if (lastSlash === i - 1 || dots === 1) {
      } else if (dots === 2) {
        if (res.length < 2 || lastSegmentLength !== 2 || res.charCodeAt(res.length - 1) !== 46 || res.charCodeAt(res.length - 2) !== 46) {
          if (res.length > 2) {
            const lastSlashIndex = res.lastIndexOf("/");
            if (lastSlashIndex === -1) {
              res = "";
              lastSegmentLength = 0;
            } else {
              res = res.slice(0, lastSlashIndex);
              lastSegmentLength = res.length - 1 - res.lastIndexOf("/");
            }
            lastSlash = i;
            dots = 0;
            continue;
          } else if (res.length !== 0) {
            res = "";
            lastSegmentLength = 0;
            lastSlash = i;
            dots = 0;
            continue;
          }
        }
        if (allowAbove) {
          res += res.length > 0 ? "/.." : "..";
          lastSegmentLength = 2;
        }
      } else {
        if (res.length > 0) res += "/" + path.slice(lastSlash + 1, i);
        else res = path.slice(lastSlash + 1, i);
        lastSegmentLength = i - lastSlash - 1;
      }
      lastSlash = i;
      dots = 0;
    } else if (code === 46 && dots !== -1) {
      ++dots;
    } else {
      dots = -1;
    }
  }
  return res;
}
var __path = {
  sep: "/",
  delimiter: ":",
  isAbsolute: (p) => String(p).startsWith("/"),
  normalize(p) {
    p = String(p);
    if (p.length === 0) return ".";
    const absolute = p.startsWith("/");
    const trailing = p.endsWith("/");
    let out = __normalizeString(p, !absolute);
    if (out.length === 0) {
      if (absolute) return "/";
      return trailing ? "./" : ".";
    }
    if (trailing) out += "/";
    return absolute ? "/" + out : out;
  },
  join(...parts) {
    const joined = parts.filter((part) => String(part).length > 0).join("/");
    return joined.length === 0 ? "." : __path.normalize(joined);
  },
  resolve(...parts) {
    let resolved = "";
    let absolute = false;
    for (let i = parts.length - 1; i >= -1 && !absolute; i--) {
      const part = i >= 0 ? String(parts[i]) : String(__in?.cwd ?? "/");
      if (part.length === 0) continue;
      resolved = `${part}/${resolved}`;
      absolute = part.startsWith("/");
    }
    resolved = __normalizeString(resolved, !absolute);
    return absolute ? `/${resolved}` : resolved.length > 0 ? resolved : ".";
  },
  relative(from, to) {
    from = __path.resolve(from);
    to = __path.resolve(to);
    if (from === to) return "";
    const a = from === "/" ? [] : from.slice(1).split("/");
    const b = to === "/" ? [] : to.slice(1).split("/");
    let i = 0;
    while (i < a.length && i < b.length && a[i] === b[i]) i++;
    return [...a.slice(i).map(() => ".."), ...b.slice(i)].join("/");
  },
  dirname(p) {
    p = String(p);
    if (p.length === 0) return ".";
    const absolute = p.startsWith("/");
    let end = -1;
    let matched = true;
    for (let i = p.length - 1; i >= 1; --i) {
      if (p.charCodeAt(i) === 47) {
        if (!matched) {
          end = i;
          break;
        }
      } else matched = false;
    }
    if (end === -1) return absolute ? "/" : ".";
    if (absolute && end === 1) return "//";
    return p.slice(0, end);
  },
  basename(p, ext) {
    p = String(p);
    let end = p.length;
    while (end > 1 && p.charCodeAt(end - 1) === 47) end--;
    const trimmed = p.slice(0, end);
    let base = trimmed.slice(trimmed.lastIndexOf("/") + 1);
    if (ext !== undefined && base.endsWith(ext) && base !== ext) base = base.slice(0, base.length - ext.length);
    return base;
  },
  extname(p) {
    const base = __path.basename(p);
    const dot = base.lastIndexOf(".");
    return dot <= 0 ? "" : base.slice(dot);
  },
  parse(p) {
    p = String(p);
    const root = p.startsWith("/") ? "/" : "";
    const base = __path.basename(p);
    const ext = __path.extname(p);
    let dir = __path.dirname(p);
    if (dir === "." && !p.includes("/")) dir = "";
    return { root, dir, base, ext, name: ext === "" ? base : base.slice(0, base.length - ext.length) };
  },
  format(o) {
    const dir = o.dir ?? o.root ?? "";
    const base = o.base ?? `${o.name ?? ""}${o.ext ?? ""}`;
    return dir === "" ? base : dir === o.root ? `${dir}${base}` : `${dir}/${base}`;
  },
  toNamespacedPath: (p) => p,
};
__path.posix = __path;
// `os`: the facts the host's platform gives.
var __os = {
  homedir: () => __hostCall("homedir"),
  platform: () => __hostCall("platform"),
  tmpdir: () => __hostCall("tmpdir"),
  hostname: () => __hostCall("hostname"),
  EOL: "\n",
};
// `process`: the environment, working directory and process facts the
// host gives.
var process = globalThis.process ?? {
  env: new Proxy({}, {
    get(_, name) {
      if (typeof name !== "string") return undefined;
      const answer = __hostCall("rawEnv", { name });
      return answer === null ? undefined : answer;
    },
    has(_, name) {
      return typeof name === "string" && __hostCall("rawEnv", { name }) !== null;
    },
  }),
  cwd: () => __in?.cwd ?? "/",
  get pid() {
    return __hostCall("pid");
  },
  get platform() {
    return __hostCall("platform");
  },
  version: "v24.3.0",
  versions: { node: "24.3.0" },
  stdout: { isTTY: false, columns: 80 },
  uptime: () => __hostCall("uptime"),
};
