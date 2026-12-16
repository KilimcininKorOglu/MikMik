(() => {
  'use strict';
  // The realm persists across scripts. Keep the host bridge independent of
  // later changes to global constructors and static methods.
  const NativeObject = globalThis.Object, Array = globalThis.Array;
  const {ArrayBuffer, DataView, Date, Error, Map, Promise, RegExp, Set, String, TypeError} = globalThis;
  const Object = {prototype:NativeObject.prototype, assign:NativeObject.assign,
    create:NativeObject.create, entries:NativeObject.entries, freeze:NativeObject.freeze,
    defineProperty:NativeObject.defineProperty, getPrototypeOf:NativeObject.getPrototypeOf, is:NativeObject.is, keys:NativeObject.keys};
  const JSON = {parse:globalThis.JSON.parse, stringify:globalThis.JSON.stringify};
  const isArray=Array.isArray, arrayFrom=Array.from;
  const stringReplace=String.prototype.replace;
  // Boa gives a class constructor no source text, so the transform hands the
  // printed text of every class it creates to `__srcText`, and `toString` answers
  // from this table before it asks the engine. The replacement and the hook read
  // as native code, like the intrinsics they stand beside.
  const nativeFunctionToString = globalThis.Function.prototype.toString;
  const functionTexts = new WeakMap();
  const nativeLook = name => `function ${name}() { [native code] }`;
  const functionToString = {toString() {
    const text = functionTexts.get(this);
    return text === undefined ? nativeFunctionToString.call(this) : text;
  }}.toString;
  const registerText = {__srcText(fn, text) { functionTexts.set(fn, text); return fn; }}.__srcText;
  functionTexts.set(functionToString, nativeLook('toString'));
  functionTexts.set(registerText, nativeLook('__srcText'));
  Object.defineProperty(globalThis.Function.prototype, 'toString', {value:functionToString, writable:true, enumerable:false, configurable:true});
  // Not writable, configurable or enumerable: a script cannot take it away or tell it apart.
  Object.defineProperty(globalThis, '__srcText', {value:registerText});
  // The oracle freezes these realm prototypes before evaluating user code.
  for (const p of [NativeObject.prototype, globalThis.Function.prototype, Array.prototype, globalThis.Promise.prototype]) Object.freeze(p);
  // Strip inherited and user-provided toJSON hooks before crossing the bridge.
  function bridgeCopy(value, ancestors=[]) {
    if (value === null || typeof value !== 'object') return value;
    if (ancestors.includes(value)) throw new TypeError('Converting circular structure to JSON');
    const array=isArray(value), proto=Object.getPrototypeOf(value);
    if (!array && proto!==Object.prototype && proto!==null)
      throw new TypeError('Pass only strings, numbers, booleans, null, arrays and plain objects.');
    ancestors.push(value);
    const copy=array ? [] : Object.create(null);
    if (array) {
      for (let i=0; i<value.length; i++) if (i in value) copy[i]=bridgeCopy(value[i],ancestors);
    } else {
      for (const key of Object.keys(value)) {
        const item=value[key];
        if (key !== 'toJSON' || typeof item !== 'function') copy[key]=bridgeCopy(item,ancestors);
      }
    }
    if(array) copy.length=value.length;
    ancestors.pop();
    return copy;
  }
  const host = globalThis.__host, sleepHost = globalThis.__sleep;
  const setTimer = globalThis.__setTimeout, clearTimer = globalThis.__clearTimeout;
  const emit = globalThis.__emit;
  for (const key of ['__host', '__sleep', '__setTimeout', '__clearTimeout', '__emit']) delete globalThis[key];
  // `inspect.js` loads first and leaves its `util` exports here, with the brand checks the result's copy uses.
  const {inspect, inspectData, isOrdinary, isPromise, isError, isProxy} = globalThis.__inspect;
  delete globalThis.__inspect;
  const PromisePrototype = Promise.prototype, getOwnPropertyDescriptor = NativeObject.getOwnPropertyDescriptor, isView = ArrayBuffer.isView;
  const setHas = Set.prototype.has;
  const errorPrototypes = new Set([Error, EvalError, RangeError, ReferenceError, SyntaxError, TypeError, URIError, AggregateError, globalThis.SuppressedError]
    .filter(C => typeof C === 'function').map(C => C.prototype));
  // The options the oracle's result formatter passes `util.inspect` (byte 373757125: `Xt`).
  const inspectOptions = {colors:false, depth:10, customInspect:false, maxStringLength:30000, maxArrayLength:1000};
  const render = v => typeof v === 'string' && v.trim() !== '' ? v : inspect(v, inspectOptions);
  const call = async (kind, payload) => {
    const encoded=JSON.stringify(bridgeCopy(payload));
    let reply;
    try { reply=await host(kind,encoded); }
    catch (error) {
      const detail = JSON.parse(error.message);
      const result = new Error(detail.message);
      result.code = detail.code;
      throw result;
    }
    return revive(JSON.parse(reply));
  };
  // A key the host reports as `{"$undefined":1}` keeps its place with the value `undefined`.
  const revive = v => {
    if (v === null || typeof v !== 'object') return v;
    if (isArray(v)) { for (let i = 0; i < v.length; i++) v[i] = revive(v[i]); return v; }
    for (const key of Object.keys(v)) {
      const item = v[key];
      if (item !== null && typeof item === 'object' && !isArray(item) && Object.keys(item).length === 1 && item.$undefined === 1) v[key] = undefined;
      else v[key] = revive(item);
    }
    return v;
  };
  const string = v => v == null ? '' : String(v);
  const badText = (v, who) => {
    const kind = v === null ? 'null' : isArray(v) ? 'array' : typeof v;
    const text = kind === 'object' ? String(v) : '';
    if (['undefined', 'null', 'function', 'array'].includes(kind) || (text.startsWith('[object ') && text.endsWith(']'))) return `${who} must be a string (got ${kind}). Nothing was written.`;
  };
  const halfAtStart = text => (text.charCodeAt(0) & 0xfc00) === 0xdc00 ? 1 : 0;
  const halfAtEnd = text => (text.charCodeAt(text.length - 1) & 0xfc00) === 0xd800 ? 1 : 0;
  const count = (hay, needle) => {
    if (needle.length === 0) return 0;
    let n = 0, at = hay.indexOf(needle);
    while (at !== -1) { n++; at = hay.indexOf(needle, at + needle.length); }
    return n;
  };
  const note = text => emit('stderr', text + '\n');
  const noteSameText = (which, text) => note('[' + which + ': skipped, unchecked, because old and new text are the same: ' + JSON.stringify(text.length > 60 ? text.slice(0, 60) + '...' : text) + ']');
  const readFile = path => call('read_file', {path});
  const editOnce = async (path, old, next, all, notesMiss) => {
    const r = await call('edit_once', {path, old, next, all, notesMiss});
    if (r !== null && typeof r === 'object' && typeof r.note === 'string') { note(r.note); delete r.note; }
    return r;
  };
  const noteMiss = async (path, text, old) => { const line = await call('note_missed_edit', {path, text, old}); if (line) note(line); };
  const fail = (soft, message, replacements) => { if (soft) return {ok:false, replacements, error:message}; throw new Error(message); };
  async function edit(path, a, b, c) {
    let bad = badText(path, 'edit: the path');
    const p = string(path);
    if (isArray(a) && b !== null && !isArray(b) && badText(b, '') !== undefined) {
      const opts = b ?? {};
      const all = opts.all === true, soft = opts.soft === true;
      const pairs = a.map((pair, i) => {
        if (!isArray(pair) || pair.length !== 2) { bad ??= 'edit: edit ' + (i + 1) + ' must be [old, new]'; return ['', '']; }
        const [o, n] = pair;
        bad ??= badText(o, 'edit: the old text of edit ' + (i + 1)) ?? badText(n, 'edit: the new text of edit ' + (i + 1));
        return [string(o), string(n)];
      });
      if (bad !== undefined) return fail(soft, bad, 0);
      const r = await readFile(p);
      if (r === null || typeof r !== 'object' || !('ok' in r)) return fail(soft, 'edit: ' + p + ': ' + (r && r.error), 0);
      let text = r.ok.content;
      for (let i = 0; i < pairs.length; i++) {
        const [o, n] = pairs[i];
        if (o.length === 0) return fail(soft, 'edit ' + (i + 1) + ' of ' + pairs.length + ': old text is empty; the file is untouched', 0);
        if (o === n) continue;
        const m = count(text, o);
        if (!soft && (m === 0 || (m > 1 && !all)) && count(r.ok.content, o) === m) await noteMiss(p, r.ok.content, o);
        if (m === 0) return fail(soft, 'edit ' + (i + 1) + ' of ' + pairs.length + ': text not found in ' + p + ' (after the edits before it); the file is untouched.\nText: ' + o, 0);
        if (m > 1 && !all) return fail(soft, 'edit ' + (i + 1) + ' of ' + pairs.length + ': found ' + m + ' matches in ' + p + ', and an edit must match exactly once; the file is untouched. Pass {all: true} to replace every match, or give more surrounding text.', 0);
        const at = text.indexOf(o);
        const before = text.slice(at - halfAtStart(o), at);
        const after = text.slice(at + o.length, at + o.length + halfAtEnd(o));
        pairs[i] = [before + o + after, before + n + after];
        if (count(text, pairs[i][0]) !== m) return fail(soft, 'edit ' + (i + 1) + ': the old text starts or ends in half of a character; the file is untouched', 0);
        text = all ? text.split(o).join(n) : text.replace(o, () => n);
      }
      let done = 0, applied = 0;
      for (let i = 0; i < pairs.length; i++) {
        const [o, n] = pairs[i];
        if (o === n) { noteSameText('edit ' + (i + 1) + ' of ' + pairs.length + ' in ' + p, o); continue; }
        const rr = await editOnce(p, o, n, all, !soft);
        if (rr === null || typeof rr !== 'object' || !('ok' in rr)) return fail(soft, 'edit ' + (i + 1) + ' of ' + pairs.length + ' failed after ' + applied + ' were applied: ' + (rr && rr.error), done);
        done += rr.ok.replacements;
        applied++;
      }
      return {ok:true, replacements:done};
    }
    const opts = (c !== null && typeof c === 'object' ? c : {});
    const soft = opts.soft === true;
    bad ??= badText(a, 'edit: the old text') ?? badText(b, 'edit: the new text');
    if (bad !== undefined) return fail(soft, bad, 0);
    const old = string(a), next = string(b);
    if (old !== '' && old === next) { noteSameText('edit ' + p, old); return {ok:true, replacements:0}; }
    if (halfAtStart(old) + halfAtEnd(old) > 0) return edit(p, [[old, next]], {all: opts.all === true, soft});
    const r = await editOnce(p, old, next, opts.all === true, !soft);
    if (r === null || typeof r !== 'object' || !('ok' in r)) return fail(soft, string(r && r.error), 0);
    return {ok:true, replacements:r.ok.replacements};
  }
  async function write(path, content) {
    const bad = badText(path, 'write: the path') || badText(content, 'write: the content');
    if (bad) throw new Error(bad);
    return call('write', {path:string(path), content:string(content)});
  }
  function file(path) {
    const name = string(path), text = () => call('read_text', {path:name});
    return Object.freeze({name, text, async json(){return JSON.parse(await text());}, async lines(){return (await text()).split('\n');}, async exists(){return (await call('stat',{path:name})).exists;}, async slice(offset=1, limit){return (await text()).split('\n').slice(Math.max(0, offset - 1), limit === undefined ? undefined : Math.max(0, offset - 1) + limit).join('\n');}});
  }
  const escape = value => "'" + stringReplace.call(String(value), /'/g, "'\\''") + "'";
  const regExpExec = RegExp.prototype.exec, apply = Reflect.apply;
  const matches = (pattern, text) => apply(regExpExec, pattern, [text]) !== null;
  const leavesOutput = /(?:^|[^-=2>]|[^ \t\n]2)>(?!&[0-9]|[ \t]*\/dev\/null[ \t\n;&|)])|[$<]\((?!\()|[^|]\|[^|]/;
  const keepsStart = /^(?:if|then|else|elif|do|while|until|for|function|time|!|\{)$/;
  const decodedInQuotes = "text that could run as shell syntax here: echo, print or printf can decode a backslash in it, and print or printf's format an apostrophe or a %, so the quotes $ adds can end early in what the command writes or pipes.\nThe value may be outside data, so check it first. printf '%s\\n' \"...${x}...\" keeps those quotes.";
  const inOwnQuotes = "text that could run as shell syntax here: the quotes $ adds do not protect it inside quote marks of your own.\nThe value may be outside data, so check it first. If another program runs the quoted text as code, keep x out of that text and pass it as an argument: sh -c 'cmd \"$1\"' sh ${x}, or jq --arg x ${x}. For ssh, write ${'cmd ' + $.escape(x)}. Otherwise write ${x} bare: \"$HOME/\"${x}, ${'fix: ' + x}. For the shell's own ${ or backtick, write \\${ or \\`.";
  function refuseShellValue(strings, index, path, why) {
    const before = strings.slice(0, index + 1).join('${}'), after = strings.slice(index + 1).join('${}');
    const place = (before.length > 60 ? '...' : '') + before.slice(-60) + '${?}' + after.slice(0, 60) + (after.length > 60 ? '...' : '');
    throw new Error('$ did not run this command: ' + (path ? 'item ' + path + ' of ' : '') +
      '${} value ' + (index + 1) + ' of ' + (strings.length - 1) + ' (the ${?} in ' + JSON.stringify(place) + ') is ' + why);
  }
  // Only literal shell syntax can start a command or consume printf's format.
  // A substitution runs in a new command context even inside double quotes.
  function shellTemplate(strings, values) {
    const level = () => ({start:true, word:undefined, quoted:false, quote:'', redirect:false, decoder:'', test:false});
    const stack = [];
    let s = level(), comment = false, script = '', decoded, unsafe;
    const endWord = () => {
      const word = s.word;
      if (word === undefined) return;
      if (s.start && !s.quoted) s.decoder = word;
      else if (s.decoder === 'printf' && word !== '--' && !matches(/^[0-9]+$/, word) && !s.redirect) s.decoder = '';
      s.start &&= !s.quoted && matches(keepsStart, word);
      if (!s.quoted && word === '[[') s.test = true;
      if (s.test && !s.quoted && word === ']]') { s.test = false; s.start = true; }
      s.word = undefined;
      s.quoted = s.redirect = false;
    };
    const scan = text => {
      script += text;
      for (let i = 0; i < text.length; i++) {
        const c = text[i], next = text[i + 1];
        if (comment && c !== '\n') continue;
        comment = false;
        if (s.quote === "'") {
          if (c === "'") s.quote = '';
          else s.word += c;
        } else if (c === '\\' && next !== undefined) {
          i++;
          if (next !== '\n') { s.quoted = true; s.word = (s.word ?? '') + c + next; }
        } else if (c === '"' || (c === "'" && !s.quote)) {
          s.word ??= '';
          s.quoted = true;
          s.quote = s.quote ? '' : c;
        } else if ((c === '$' || (!s.quote && (c === '<' || c === '>'))) && next === '(') {
          s.word = (s.word ?? '') + '\0';
          stack.push(s); s = level(); i++;
        } else if (s.quote) s.word += c;
        else if (c === '#' && s.word === undefined) comment = true;
        else if (c === '(') { stack.push(s); s = level(); }
        else if (c === ')' && stack.length) s = stack.pop();
        else if (c === '>' || c === '<' || (c === '&' && next === '>')) {
          endWord();
          s.redirect = true;
          s.start = false;
          if (next === '&' || next === '|' || next === '>') i++;
        } else if (c === ' ' || c === '\t') endWord();
        else if (c === ';' || c === '|' || c === '&' || c === '\n') {
          endWord();
          s.start = !s.test;
          s.decoder = '';
        } else s.word = (s.word ?? '') + c;
      }
    };
    function interpolate(value, index, path) {
      if (isArray(value)) return value.map((item, i) => {
        if (i) scan(' ');
        return interpolate(item, index, path + '[' + i + ']');
      }).join(' ');
      if (value && typeof value === 'object' && 'raw' in value) {
        const raw = String(value.raw);
        scan(raw);
        return raw;
      }
      const text = String(value);
      if (!unsafe && s.quote === '"' && !comment) {
        if (text !== '$' && matches(/["$\x60\n\r\u2028\u2029]|\\(?![A-Za-z0-9.])/, text)) {
          unsafe = {index, path};
        } else if (!decoded && !s.redirect && (s.decoder === 'echo' ? matches(/\\/, text) :
            (s.decoder === 'print' || s.decoder === 'printf') && matches(/['\\%]/, text))) {
          decoded = {index, path};
        }
      }
      script += '%';
      s.word = (s.word ?? '') + '\0';
      s.quoted = true;
      return escape(text);
    }
    let command = strings[0];
    scan(command);
    for (let i = 0; i < values.length; i++) {
      command += interpolate(values[i], i, '') + strings[i + 1];
      scan(strings[i + 1]);
    }
    if (decoded && matches(leavesOutput, stringReplace.call(script, /\\\n/g, '') + '\n')) {
      refuseShellValue(strings, decoded.index, decoded.path, decodedInQuotes);
    }
    if (unsafe) refuseShellValue(strings, unsafe.index, unsafe.path, inOwnQuotes);
    return command;
  }
  class ShellError extends Error {
    constructor(out) { super(`Command failed with exit code ${out.exitCode}:\n${out.output}\n($ throws on a non-zero exit, as Bun.$ does; use (await $\`cmd\`.nothrow()).exitCode to inspect it instead)`); this.name = 'ShellError'; for (const k of ['stdout','stderr','exitCode','running','unsandboxedRetry','truncated']) if (k in out) this[k] = out[k]; }
  }
  class ShellCommand {
    constructor(command, timeout) { this.command=command; this.options={timeout_ms:timeout,wantsWhole:false,quiet:false,throws:true}; this.throwOnError=true; this.promise=undefined; }
    nothrow(){this.throwOnError=false;this.options.throws=false;return this;}
    throws(on){this.throwOnError=!!on;this.options.throws=!!on;return this;}
    quiet(){this.options.quiet=true;return this;}
    timeout(ms){this.options.timeout_ms=ms;return this;}
    cwd(dir){this.options.cwd=dir;return this;}
    env(vars){this.options.env=Object.entries(vars);return this;}
    run(){
      if (!this.promise) this.promise = call('shell', {command:this.command, ...this.options}).then(value => {
        const out = {...value, toString(){return this.output;}};
        out.text = () => { if (out.running) throw new ShellError(out); return out.stdout; };
        out.lines = () => out.text().split('\n'); out.json = () => JSON.parse(out.text());
        this.whole=out.whole;
        if (this.throwOnError && (out.error || (out.exitCode !== null && out.exitCode !== 0))) throw new ShellError(out);
        return out;
      });
      return this.promise;
    }
    then(a,b){return this.run().then(a,b);}
    catch(a){return this.run().catch(a);}
    finally(a){return this.run().finally(a);}
    async text(){if(!this.promise)this.options.wantsWhole=true;return (await this.run()).text();}
    async lines(){if(!this.promise)this.options.wantsWhole=true;return (await this.run()).lines();}
    async json(){if(!this.promise)this.options.wantsWhole=true;return (await this.run()).json();}
  }
  function $(first, ...values) {
    if (typeof first === 'string') return new ShellCommand(first, values[0]);
    return new ShellCommand(values.length ? shellTemplate(first, values) : first[0]);
  }
  $.escape=escape; $.ShellError=ShellError;
  const ring=[]; const ringLengths=[]; let dropped=0, ringSize=0;
  // 371915148 `de`: a string logs as it is, anything else as `JSON.stringify(v, null, 2)`
  // (`String(v)` where that throws; a value JSON cannot print logs as nothing).
  const logText = v => { if (typeof v === 'string') return v; try { return JSON.stringify(v, null, 2); } catch { return String(v); } };
  const line = args => args.map(logText).join(' ');
  function log(...args){emit('stdout', line(args)+'\n');}
  // Ring bounds and truncation follow the oracle at byte 371808525.
  const consoleWrite = (...args) => {
    const text=line(args), length=text.length, half=1048576/2-256;
    ring.push(length<=1048576 ? text : `${text.slice(0,half)}\n… [${length-2*half} characters of this console line were not kept] …\n${text.slice(-half)}`);
    ringLengths.push(length); ringSize+=length;
    while(ring.length>2000 || (ringSize>1048576 && ring.length>1)){ring.shift();ringSize-=ringLengths.shift();dropped++;}
  };
  const consoleObject = Object.freeze({log:consoleWrite,info:consoleWrite,debug:consoleWrite,warn:consoleWrite,error:consoleWrite,tail(n=20){const selected=ring.slice(-(n>0?n:20)), omitted=ring.length-selected.length;return (omitted?`…[+${omitted} lines]\n`:'')+selected.join('\n');},buffer(){return ring.join('\n');},dropped(){return dropped;}});
  function preview(value,n=200){const s=String(value);return s.length>n?s.slice(0,n)+`…[+${s.length-n} chars]`:s;}
  const alphabet='ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
  function btoa(data){let s=String(data),out='';for(let i=0;i<s.length;i+=3){let a=s.charCodeAt(i),b=s.charCodeAt(i+1),c=s.charCodeAt(i+2);if(a>255||b>255||c>255)throw new TypeError('Invalid character');out+=alphabet[a>>2]+alphabet[((a&3)<<4)|(isNaN(b)?0:b>>4)]+(isNaN(b)?'=':alphabet[((b&15)<<2)|(isNaN(c)?0:c>>6)])+(isNaN(c)?'=':alphabet[c&63]);}return out;}
  function atob(data){let s=String(data).replace(/[\t\n\f\r ]/g,'');if(s.length%4===1||!/^[A-Za-z0-9+/]*={0,2}$/.test(s)||(/=/.test(s)&&s.length%4!==0))throw new TypeError('Invalid character');s=s.replace(/=+$/,'');let bits=0,n=0,out='';for(const ch of s){bits=(bits<<6)|alphabet.indexOf(ch);n+=6;if(n>=8){n-=8;out+=String.fromCharCode((bits>>n)&255);}}return out;}
  const tools=Object.create(null);
  let definitions;
  function installTools(encoded) {
    definitions = JSON.parse(encoded);
    for (const def of definitions) {
      const fn = async input => {try{return await call('tool',{name:def.name,input});}catch(e){if(def.name.startsWith('mcp__'))throw e;return {error:String(e.message)};}};
      tools[def.name]=fn; globalThis[def.name]=fn;
    }
    tools.list=()=>definitions.map(d=>d.name);
  }
  // `Jr` (2.1.337 371731768): the words must be a string with something in it; `max` counts when it is a
  // whole number above zero, at most 25, else 8. The host ranks the session's tools against them.
  async function searchTools(query,max){if(typeof query!=='string'||query.trim()==='')throw Error("searchTools: pass the words to look for, e.g. searchTools('slack message')");return call('search_tools',{query,max:max!==undefined&&Number.isInteger(max)&&max>0?Math.min(max,25):8});}
  // `describeTool` (`Jr`, `Tu`, `Yr`): a tool's description cut at 20,000 characters for an MCP tool and 4,000
  // for another, the Read tool's notes for a script in place of the ones for a call, and its input schema.
  const readLinesNote='- Results are returned using cat -n format, with line numbers starting at 1';
  async function describeTool(name){
    if(typeof name!=='string')throw Error(`describeTool: pass a tool name (a string), not a ${name.typeOf}`);
    const d=definitions.find(x=>x.name===name);
    if(d===undefined)throw Error(`describeTool: no tool named ${name}. searchTools('words') finds one.`);
    const mcp=d.name.startsWith('mcp__');
    let text=d.description;
    if(d.name==='Read'&&!mcp)text=text.split('\n').filter(l=>!l.includes('up to 2000 lines')).map(l=>l.startsWith(readLinesNote)?'- For a text file on this machine, a script gets the text in `file.content`, with no line numbers: the whole file (up to 256 MiB) unless it passes `offset` or `limit`':l).join('\n');
    const cap=mcp?20000:4000;
    return {name:d.name,description:text.length<=cap?text:`${text.slice(0,cap)}\u2026`,inputSchema:d.input_schema};
  }
  const intervals=new Map(); let nextInterval=-1;
  function setIntervalFn(fn,ms=0){const id=nextInterval--;const tick=()=>{if(!intervals.has(id))return;fn();if(intervals.has(id))intervals.set(id,setTimer(tick,ms));};intervals.set(id,setTimer(tick,ms));return id;}
  function clearIntervalFn(id){if(intervals.has(id)){clearTimer(intervals.get(id));intervals.delete(id);}}
  // `resolveDeep` (2.1.337, the sealed realm's helper after `_readsQuietly`
  // at 371886194): the value a script returns is awaited once, itself when it
  // is a plain promise; then each plain promise among its own enumerable data
  // properties, which takes its place in the object. Nothing deeper is
  // awaited, so a promise anywhere else is shown in fixed words, and no
  // getter, trap or `then` of the script's runs for the awaiting. A rejection
  // becomes `{error}` with the error's text (`McpToolError`: 371697582).
  const quiet = o => o !== null && (typeof o === 'object' || typeof o === 'function') && !isProxy(o);
  const own = (o, k) => { const d = quiet(o) ? getOwnPropertyDescriptor(o, k) : undefined; return d !== undefined && 'value' in d ? d.value : undefined; };
  const isPlainPromise = o => quiet(o) && Object.getPrototypeOf(o) === PromisePrototype &&
    getOwnPropertyDescriptor(o, 'then') === undefined && getOwnPropertyDescriptor(o, 'constructor') === undefined;
  // Whether reading o[key] runs no getter or trap and gives no object.
  const readsQuietly = (o, key) => {
    for (let hops = 0; hops < 64; hops++) {
      if (o === null || setHas.call(errorPrototypes, o)) return true;
      if (isProxy(o)) return false;
      const d = getOwnPropertyDescriptor(o, key);
      if (d !== undefined) return 'value' in d && (d.value === null || (typeof d.value !== 'object' && typeof d.value !== 'function'));
      o = Object.getPrototypeOf(o);
    }
    return false;
  };
  const unprintable = '<unprintable thrown value>';
  // The error's text, or a `$` result's; else the thrown object when its message reads quietly.
  const errorOf = e => {
    const reads = quiet(e) && readsQuietly(e, 'message');
    const m = reads ? e.message : own(e, 'message');
    if (typeof m === 'string') return m;
    const output = own(e, 'output'), code = own(e, 'exitCode');
    if (typeof output === 'string' && typeof own(e, 'stdout') === 'string' && (typeof code === 'number' || code === null)) return output;
    if (typeof e === 'object' && (reads || m !== undefined)) return e;
    return e !== null && (typeof e === 'object' || typeof e === 'function') ? unprintable : String(e);
  };
  const wordsOf = e => { const error = errorOf(e); return typeof error === 'string' ? error : unprintable; };
  const copiedErrorOf = (e, seen) => { try { return copy(errorOf(e), seen); } catch { return unprintable; } };
  const field = (o, k, value) => Object.defineProperty(o, k, {value, writable:true, enumerable:true, configurable:true});
  const promiseWords = '[a promise that was not awaited: add await to get its value]';
  // 2.1.346's result copier reads only own data descriptors. Holes and
  // accessors become undefined; a script's prototype does not cross over.
  function copy(v, seen) {
    if (typeof v === 'function' || isProxy(v)) return undefined;
    if (isPromise(v)) return promiseWords;
    if (!v || typeof v !== 'object') return v;
    if (seen.has(v)) return seen.get(v);
    if (isArray(v)) {
      const a = new Array(v.length);
      seen.set(v, a);
      for (let i = 0; i < v.length; i++) a[i] = copy(own(v, i), seen);
      return a;
    }
    if (isOrdinary(v)) {
      const o = {};
      seen.set(v, o);
      for (const k of Object.keys(v)) field(o, k, copy(own(v, k), seen));
      return o;
    }
    if(v instanceof Map){const m=new Map();seen.set(v,m);for(const [k,x] of v)m.set(copy(k,seen),copy(x,seen));return m;}
    if(v instanceof Set){const s=new Set();seen.set(v,s);for(const x of v)s.add(copy(x,seen));return s;}
    return v;
  }
  async function resolveDeep(v) {
    const seen = new Map();
    try { if (isPlainPromise(v)) v = await v; else await undefined; } catch (e) {
      if (own(e, 'name') === 'McpToolError') {
        const failure = {error: wordsOf(e), mcpToolError: true};
        const tool = own(e, 'toolName');
        if (typeof tool === 'string') field(failure, 'toolName', tool);
        return {...failure, error: copiedErrorOf(e, seen)};
      }
      return {error: copiedErrorOf(e, seen)};
    }
    // Keep the await above: queued microtasks may still mutate the result.
    // A formatted container is a non-blank string, passed through by render.
    if (v !== null && typeof v === 'object') {
      const text = inspectData(v);
      if (text !== undefined) return text;
    }
    const shown = [];
    if (typeof v === 'object' && quiet(v) && !isError(v) && !isArray(v) && !isView(v)) {
      try {
        for (const k of Object.keys(v)) {
          const val = own(v, k);
          if (!isPlainPromise(val)) continue;
          let value;
          try { value = await val; } catch (e) {
            value = {error: wordsOf(e)};
            if (own(e, 'name') === 'McpToolError') {
              value = {error: value.error, mcpToolError: true};
              const tool = own(e, 'toolName');
              if (typeof tool === 'string') field(value, 'toolName', tool);
              const detail = own(e, 'detail');
              if (detail !== null && typeof detail === 'object') field(value, 'detail', detail);
            }
            if (typeof errorOf(e) !== 'string') shown[shown.length] = [value, e];
          }
          // The script may still be running: what it put there during the wait stays.
          if (own(v, k) !== val) continue;
          field(v, k, value);
        }
      } catch {}
    }
    const result = copy(v, seen);
    for (let i = 0; i < shown.length; i++) {
      // The copy above made the failure's copy, which this finds; one that fails leaves the rest in fixed words.
      try {
        const member = copy(shown[i][0], seen);
        if (own(member, 'error') === unprintable) field(member, 'error', copy(errorOf(shown[i][1]), seen));
      } catch { break; }
    }
    return result;
  }
  // The engine check needs the helpers before any tool declarations arrive.
  // Restore the tools-first insertion order and helper precedence at bind time.
  Object.assign(globalThis, {$, file});
  return encoded => {
    delete globalThis.$;
    delete globalThis.file;
    installTools(encoded);
    Object.assign(globalThis, {$,file,edit,write,sleep:ms=>sleepHost(+ms||0),preview,log,self:globalThis,console:consoleObject,atob,btoa,searchTools,describeTool,tools,setTimeout:setTimer,clearTimeout:clearTimer,setInterval:setIntervalFn,clearInterval:clearIntervalFn,__render:async v=>{v=await resolveDeep(v);if(v===undefined)return undefined;if(v && Object.getPrototypeOf(v)===Object.prototype){const entries=Object.entries(v);if(entries.length && entries.every(([k,x])=>typeof x==='string'&&k!=='stdout'&&k!=='stderr'&&k!=='error'&&k!=='result'))return entries.map(([k,x])=>`${k}:\n${x}`).join('\n\n');}return render(v);},__renderError:e=>{if(e instanceof Error){const n=String(e.name),m=String(e.message);return m===''?n:`${n}: ${m}`;}return inspect(e, inspectOptions);}});
  };
})();
