// Bun's workflow VM defaults to en-US even when macOS prefers another
// region. Keep the system engine's formatters and explicit locale choices.
(() => {
  'use strict';
  const apply = Reflect.apply;
  const defaultLocale = (prototype, name) => {
    const format = prototype[name];
    Object.defineProperty(prototype, name, {value: {
      [name](locales = 'en-US', options) {
        return apply(format, this, [locales, options]);
      }
    }[name]});
  };
  defaultLocale(Number.prototype, 'toLocaleString');
  defaultLocale(BigInt.prototype, 'toLocaleString');
  defaultLocale(Date.prototype, 'toLocaleString');
  defaultLocale(Date.prototype, 'toLocaleDateString');
  defaultLocale(Date.prototype, 'toLocaleTimeString');
})();

// Runs in the system's JavaScriptCore before the bootstrap (macOS,
// `workflow_js::native`). The reference runs a workflow in Bun's
// JavaScriptCore (its vm runner, 2.1.337 darwin @362264723), whose
// `JSON.parse` reads a number's digits with fast_float: an exponent with no
// digits after it (`1e`, `[1.5E+]`) ends the number before its `e`, and the
// parse fails at the `e` as at any token after a value: `Unable to parse
// JSON string` at the top, `Expected ']'` in an array, `Expected '}'` in an
// object. macOS 26's JavaScriptCore fails at the number instead, with its
// lexer's `Exponent symbols should be followed by …` (macOS 27's answers as
// Bun's); there, the failure is read again as the reference's.
(() => {
  'use strict';
  const nativeParse = JSON.parse;
  const NativeSyntaxError = SyntaxError;
  const bare = "JSON Parse error: Exponent symbols should be followed by an optional '+' or '-' and then by at least one number";
  try { nativeParse('1e'); return; } catch (error) { if (error.message !== bare) return; }
  // Where the first number of `text` with a bare exponent has its `e`, or
  // -1. The text before it parsed, so its strings are whole.
  const number = /-?\d+(?:\.\d+)?([eE][+-]?\d*)?/y;
  const bareExponent = text => {
    for (let at = 0; at < text.length;) {
      const c = text.charCodeAt(at);
      if (c === 34) {
        for (at++; at < text.length && text.charCodeAt(at) !== 34; at++) if (text.charCodeAt(at) === 92) at++;
        at++;
      } else if (c === 45 || (c >= 48 && c <= 57)) {
        number.lastIndex = at;
        const match = number.exec(text);
        if (match === null) return -1;
        const exponent = match[1];
        if (exponent !== undefined && !/\d/.test(exponent)) return at + match[0].length - exponent.length;
        at = number.lastIndex;
      } else {
        at++;
      }
    }
    return -1;
  };
  Object.defineProperty(JSON, 'parse', {value: {parse(text, reviver) {
    try {
      return nativeParse(text, reviver);
    } catch (error) {
      if (!(error instanceof NativeSyntaxError) || error.message !== bare) throw error;
      const string = `${text}`;
      const at = bareExponent(string);
      if (at < 0) throw error;
      // A `:` stands where the `e` was: after a value it is unexpected in
      // every state, and leaves no lexer message of its own.
      nativeParse(`${string.slice(0, at)}:`);
      throw error;
    }
  }}.parse, writable: true, enumerable: false, configurable: true});
})();
