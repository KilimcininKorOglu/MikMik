// Runs in Boa before the bootstrap (`workflow_js::boa`), on Linux and
// Windows. The reference runs a workflow in Bun's JavaScriptCore; this makes
// Boa answer as JavaScriptCore where the answer lies outside the engine's
// core. Frames of this file and the bootstrap are named `workflow-engine.js`,
// which the bootstrap leaves out of a failure's frames.
(() => {
  'use strict';
  const defineProperty = Object.defineProperty, apply = Reflect.apply, fromCharCode = String.fromCharCode;
  const toNumber = Number, isArray = Array.isArray, keysOf = Object.keys, is = Object.is;
  const hidden = (target, name, value) => defineProperty(target, name, {value, writable: true, enumerable: false, configurable: true});
  const put = (target, key, value) => defineProperty(target, key, {value, writable: true, enumerable: true, configurable: true});
  // `at name (location)` lines; this file's own frames come first in an
  // error it makes, and give way to the native frame JavaScriptCore shows.
  const lines = stack => typeof stack === 'string' ? stack.split('\n').filter(line => line !== '') : [];
  const engineFrame = line => line.endsWith(')') && line.includes(' (workflow-engine.js:');
  // The bootstrap's disposable stacks and `SuppressedError` word their
  // errors as the reference's engine does; Boa's own give way to them.
  for (const name of ['SuppressedError', 'DisposableStack', 'AsyncDisposableStack']) delete globalThis[name];
  const asNative = (error, name) => {
    const frames = lines(error.stack);
    let first = 0;
    while (first < frames.length && engineFrame(frames[first])) first++;
    hidden(error, 'stack', [`    at ${name} (native)`, ...frames.slice(first)].join('\n') + '\n');
    return error;
  };
  // JSON.parse as JavaScriptCore's LiteralParser reads strict JSON: its error
  // messages, numbers past the double range read as Infinity or 0, unpaired
  // surrogates kept, and no nesting limit. Boa's parser runs first; this one
  // when Boa refuses the text or it nests deeper than Boa's parser recurses.
  const OTHER = 0, EOF = 1, ERROR = 2, LBRACE = 3, RBRACE = 4, LBRACKET = 5, RBRACKET = 6, COMMA = 7, COLON = 8, STRING = 9, NUMBER = 10, LITERAL = 11, IDENT = 12;
  const identStart = c => (c >= 65 && c <= 90) || (c >= 97 && c <= 122) || c === 95 || c === 36;
  const digit = c => c >= 48 && c <= 57;
  const hex = c => c >= 48 && c <= 57 ? c - 48 : c >= 65 && c <= 70 ? c - 55 : c >= 97 && c <= 102 ? c - 87 : -1;
  // `{ok: true, value, sources}` or `{ok: false, message}`; `sources` is the
  // text of each primitive, in a tree beside the value (for a reviver).
  const literalParse = (text, keepSources) => {
    const n = text.length;
    let at = 0, start = 0, kind = EOF, value, lexError = '';
    const lexNumber = () => {
      if (text.charCodeAt(at) === 45) at++;
      if (at < n && text.charCodeAt(at) === 48) at++;
      else if (at < n && text.charCodeAt(at) >= 49 && text.charCodeAt(at) <= 57) { at++; while (at < n && digit(text.charCodeAt(at))) at++; }
      else { lexError = 'Invalid number'; return (kind = ERROR); }
      if (at < n && text.charCodeAt(at) === 46) {
        at++;
        if (at >= n || !digit(text.charCodeAt(at))) { lexError = 'Invalid digits after decimal point'; return (kind = ERROR); }
        while (at < n && digit(text.charCodeAt(at))) at++;
      }
      // An exponent without digits is not the number's: it ends before it.
      if (at < n && (text.charCodeAt(at) | 32) === 101) {
        let next = at + 1;
        if (next < n && (text.charCodeAt(next) === 43 || text.charCodeAt(next) === 45)) next++;
        if (next < n && digit(text.charCodeAt(next))) { at = next; while (at < n && digit(text.charCodeAt(at))) at++; }
      }
      value = toNumber(text.slice(start, at));
      return (kind = NUMBER);
    };
    const lexString = () => {
      let out = '', run = ++at;
      for (;;) {
        if (at >= n) { lexError = 'Unterminated string'; return (kind = ERROR); }
        const c = text.charCodeAt(at);
        if (c === 34) { value = out + text.slice(run, at++); return (kind = STRING); }
        if (c < 32) { lexError = 'Unterminated string'; return (kind = ERROR); }
        if (c !== 92) { at++; continue; }
        out += text.slice(run, at);
        if (++at >= n) { lexError = 'Unterminated string'; return (kind = ERROR); }
        switch (text.charCodeAt(at)) {
          case 34: out += '"'; break;
          case 92: out += '\\'; break;
          case 47: out += '/'; break;
          case 98: out += '\b'; break;
          case 102: out += '\f'; break;
          case 110: out += '\n'; break;
          case 114: out += '\r'; break;
          case 116: out += '\t'; break;
          case 117: {
            if (n - at - 1 < 4) { lexError = '\\u must be followed by 4 hex digits'; return (kind = ERROR); }
            let code = 0;
            for (let i = 1; i <= 4; i++) {
              const h = hex(text.charCodeAt(at + i));
              if (h < 0) { lexError = `"\\u${text.slice(at + 1, at + 5)}" is not a valid unicode escape`; return (kind = ERROR); }
              code = code * 16 + h;
            }
            out += fromCharCode(code);
            at += 4;
            break;
          }
          default: lexError = `Invalid escape character ${text[at]}`; return (kind = ERROR);
        }
        run = ++at;
      }
    };
    const lex = () => {
      while (at < n) {
        const c = text.charCodeAt(at);
        if (c === 32 || c === 9 || c === 10 || c === 13) at++;
        else break;
      }
      start = at;
      if (at >= n) return (kind = EOF);
      const c = text.charCodeAt(at);
      switch (c) {
        case 123: at++; return (kind = LBRACE);
        case 125: at++; return (kind = RBRACE);
        case 91: at++; return (kind = LBRACKET);
        case 93: at++; return (kind = RBRACKET);
        case 44: at++; return (kind = COMMA);
        case 58: at++; return (kind = COLON);
        // JSONP's tokens, which strict JSON never accepts.
        case 46: case 61: case 40: case 41: case 59: at++; return (kind = OTHER);
        case 34: return lexString();
        case 39: lexError = "Single quotes (') are not allowed in JSON"; return (kind = ERROR);
      }
      if (c === 45 || digit(c)) return lexNumber();
      for (const [word, literal] of [['true', true], ['false', false], ['null', null]]) {
        if (text.startsWith(word, at)) { at += word.length; value = literal; return (kind = LITERAL); }
      }
      if (identStart(c)) {
        at++;
        while (at < n && (identStart(text.charCodeAt(at)) || digit(text.charCodeAt(at)))) at++;
        value = text.slice(start, at);
        return (kind = IDENT);
      }
      lexError = `Unrecognized token '${text[at]}'`;
      return (kind = ERROR);
    };
    const fail = message => ({ok: false, message: `JSON Parse error: ${lexError || message}`});
    const containers = [];
    lex();
    for (;;) {
      let item, source, opened = null;
      switch (kind) {
        case STRING: case NUMBER: case LITERAL: item = value; source = keepSources ? {source: text.slice(start, at), value} : null; break;
        case LBRACKET: opened = {target: [], array: true, key: '', index: 0, sources: keepSources ? [] : null}; break;
        case LBRACE: opened = {target: {}, array: false, key: '', index: 0, sources: keepSources ? new Map() : null}; break;
        case EOF: return fail('Unexpected EOF');
        case IDENT: return fail(`Unexpected identifier "${value}"`);
        default: return fail(`Unexpected token '${text[start]}'`);
      }
      lex();
      if (opened !== null) {
        if (opened.array ? kind === RBRACKET : kind === RBRACE) {
          lex();
          item = opened.target;
          source = opened.sources;
        } else if (opened.array) {
          containers.push(opened);
          continue;
        } else if (kind === STRING) {
          opened.key = value;
          lex();
          if (kind !== COLON) return fail("Expected ':' before value in object property definition");
          lex();
          containers.push(opened);
          continue;
        } else return fail("Expected '}'");
      }
      // A value ended: it goes to its container, which it may complete.
      for (;;) {
        const top = containers[containers.length - 1];
        if (top === undefined) return kind === EOF ? {ok: true, value: item, sources: source} : fail('Unable to parse JSON string');
        if (top.array) {
          if (top.sources) top.sources[top.index] = source;
          put(top.target, top.index++, item);
          if (kind === COMMA) {
            lex();
            if (kind === RBRACKET) return fail('Unexpected comma at the end of array expression');
            break;
          }
          if (kind !== RBRACKET) return fail("Expected ']'");
        } else {
          if (top.sources) top.sources.set(top.key, source);
          put(top.target, top.key, item);
          if (kind === COMMA) {
            lex();
            if (kind !== STRING) return fail('Property name must be a string literal');
            top.key = value;
            lex();
            if (kind !== COLON) return fail("Expected ':' before value in object property definition");
            lex();
            break;
          }
          if (kind !== RBRACE) return fail("Expected '}'");
        }
        lex();
        containers.pop();
        item = top.target;
        source = top.sources;
      }
    }
  };
  // `InternalizeJSONProperty`, with the source text of a primitive the
  // reviver has not replaced (`{source}`), as JavaScriptCore passes it.
  const internalize = (holder, key, reviver, sources) => {
    const value = holder[key];
    if (value !== null && typeof value === 'object') {
      if (isArray(value)) {
        const length = value.length;
        for (let index = 0; index < length; index++) {
          const child = internalize(value, `${index}`, reviver, isArray(sources) ? sources[index] : undefined);
          if (child === undefined) delete value[index];
          else put(value, index, child);
        }
      } else {
        for (const name of keysOf(value)) {
          const child = internalize(value, name, reviver, sources instanceof Map ? sources.get(name) : undefined);
          if (child === undefined) delete value[name];
          else put(value, name, child);
        }
      }
    }
    const primitive = sources !== null && typeof sources === 'object' && !isArray(sources) && !(sources instanceof Map) && is(sources.value, value);
    return apply(reviver, holder, [key, value, primitive ? {source: sources.source} : {}]);
  };
  const nativeParse = JSON.parse;
  const deep = globalThis.__workflowJsonDeep;
  delete globalThis.__workflowJsonDeep;
  hidden(JSON, 'parse', {parse(text, reviver) {
    const string = `${text}`;
    if (!deep(string)) {
      let value, parsed = true;
      try { value = nativeParse(string); } catch (_) { parsed = false; }
      // Called directly, so a reviver's failure shows no frame between.
      if (parsed) return typeof reviver === 'function' ? nativeParse(string, reviver) : value;
    }
    const result = literalParse(string, typeof reviver === 'function');
    if (!result.ok) throw asNative(new SyntaxError(result.message), 'parse');
    if (typeof reviver !== 'function') return result.value;
    const root = {};
    put(root, '', result.value);
    return internalize(root, '', reviver, result.sources);
  }}.parse);
  // `toLocaleString` and friends in the reference's default locale (en-US)
  // and the helper's zone (UTC); Boa has no Intl. Calls naming another
  // locale or options keep Boa's own answer.
  const plain = (locales, options) => (locales === undefined || locales === 'en-US' || locales === 'en') && options === undefined;
  const group = digits => {
    let out = '';
    for (let index = 0; index < digits.length; index++) {
      if (index > 0 && (digits.length - index) % 3 === 0) out += ',';
      out += digits[index];
    }
    return out;
  };
  // ICU's default decimal format: the shortest round-trip digits, rounded
  // half away from zero to three fraction digits, the integer grouped.
  const formatNumber = x => {
    if (x !== x) return 'NaN';
    const negative = x < 0 || (x === 0 && 1 / x < 0);
    const sign = negative ? '-' : '';
    if (x === Infinity || x === -Infinity) return `${sign}\u221e`;
    const shortest = `${negative ? -x : x}`;
    const e = shortest.indexOf('e');
    const mantissa = e < 0 ? shortest : shortest.slice(0, e);
    const dot = mantissa.indexOf('.');
    let digits = dot < 0 ? mantissa : mantissa.slice(0, dot) + mantissa.slice(dot + 1);
    let point = (dot < 0 ? mantissa.length : dot) + (e < 0 ? 0 : toNumber(shortest.slice(e + 1)));
    let lead = 0;
    while (lead < digits.length - 1 && digits[lead] === '0') { lead++; point--; }
    digits = digits.slice(lead);
    const keep = point + 3;
    if (keep < 0) { digits = '0'; point = 1; } else if (keep < digits.length) {
      const up = digits.charCodeAt(keep) >= 53;
      const kept = digits.slice(0, keep).split('');
      if (up) {
        let index = kept.length - 1;
        while (index >= 0 && kept[index] === '9') kept[index--] = '0';
        if (index < 0) { kept.unshift('1'); point++; } else kept[index] = fromCharCode(kept[index].charCodeAt(0) + 1);
      }
      digits = kept.length === 0 ? '0' : kept.join('');
      if (kept.length === 0) point = 1;
    }
    let integer, fraction;
    if (point <= 0) { integer = '0'; fraction = '0'.repeat(-point) + digits; }
    else if (point >= digits.length) { integer = digits + '0'.repeat(point - digits.length); fraction = ''; }
    else { integer = digits.slice(0, point); fraction = digits.slice(point); }
    integer = integer.replace(/^0+(?=\d)/, '');
    fraction = fraction.replace(/0+$/, '');
    return sign + group(integer) + (fraction ? `.${fraction}` : '');
  };
  const numberToLocale = Number.prototype.toLocaleString;
  hidden(Number.prototype, 'toLocaleString', {toLocaleString(locales, options) {
    const x = apply(Number.prototype.valueOf, this, []);
    return plain(locales, options) ? formatNumber(x) : apply(numberToLocale, this, [locales, options]);
  }}.toLocaleString);
  const bigintToLocale = BigInt.prototype.toLocaleString;
  hidden(BigInt.prototype, 'toLocaleString', {toLocaleString(locales, options) {
    const x = apply(BigInt.prototype.valueOf, this, []);
    if (!plain(locales, options)) return apply(bigintToLocale, this, [locales, options]);
    const text = `${x}`;
    return text[0] === '-' ? `-${group(text.slice(1))}` : group(text);
  }}.toLocaleString);
  const getTime = Date.prototype.getTime;
  // The zone's name after the offset, as JavaScriptCore writes it.
  for (const name of ['toString', 'toTimeString']) {
    const own = Date.prototype[name];
    hidden(Date.prototype, name, {[name]() {
      const text = apply(own, this, []);
      const time = apply(getTime, this, []);
      return time === time ? `${text} (Coordinated Universal Time)` : text;
    }}[name]);
  }
  // `M/D/Y, h:mm:ss AM`, the year as ICU's `y` shows it (no era).
  const dateParts = date => {
    const time = apply(getTime, date, []);
    if (time !== time) return null;
    const value = new Date(time);
    const year = value.getUTCFullYear(), hours = value.getUTCHours();
    const pad = number => number < 10 ? `0${number}` : `${number}`;
    return {
      date: `${value.getUTCMonth() + 1}/${value.getUTCDate()}/${year > 0 ? year : 1 - year}`,
      time: `${hours % 12 === 0 ? 12 : hours % 12}:${pad(value.getUTCMinutes())}:${pad(value.getUTCSeconds())} ${hours < 12 ? 'AM' : 'PM'}`,
    };
  };
  for (const [name, show] of [['toLocaleString', parts => `${parts.date}, ${parts.time}`], ['toLocaleDateString', parts => parts.date], ['toLocaleTimeString', parts => parts.time]]) {
    const own = Date.prototype[name];
    hidden(Date.prototype, name, {[name](locales, options) {
      if (!plain(locales, options)) return apply(own, this, [locales, options]);
      const parts = dateParts(this);
      return parts === null ? 'Invalid Date' : show(parts);
    }}[name]);
  }
  // `Error.captureStackTrace(target, constructor)`: the stack at the call,
  // from below the constructor's frame.
  if (typeof Error.captureStackTrace !== 'function') {
    hidden(Error, 'captureStackTrace', {captureStackTrace(target, constructor) {
      if (target === null || (typeof target !== 'object' && typeof target !== 'function')) throw asNative(new TypeError('invalid_argument'), 'captureStackTrace');
      let frames = lines(new Error().stack).filter(line => !engineFrame(line));
      const name = typeof constructor === 'function' ? constructor.name : '';
      if (name) {
        const at = frames.findIndex(line => line.startsWith(`    at ${name} (`));
        if (at >= 0) frames = frames.slice(at + 1);
      }
      hidden(target, 'stack', frames.length === 0 ? '' : `${frames.join('\n')}\n`);
    }}.captureStackTrace);
  }
})();
