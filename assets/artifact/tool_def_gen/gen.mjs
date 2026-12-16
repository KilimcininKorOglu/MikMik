// Generates `assets/artifact/tool_def.js` from the 2.1.337 bundle: the
// Artifact tool's `prompt()` (chunk 3199) and input schema `b4` (chunk 1534)
// with every definition they reach, the gate readers replaced by the inputs
// `src/tools/artifact_def.rs` passes, and zod replaced by `shim.js`.
import { load, resolve, freeIds } from "./walk.mjs";
import fs from "fs";

const mangle = (chunk, name) => `c${chunk}_${name}`;
// Definitions replaced by the host's inputs or by the zod shim.
const STOPS = {
  // gates and inputs
  "1534:q": "() => __in.gates",
  "1534:me": "() => __in.publishEdits",
  "1525:fzo": "() => __in.assetsOn",
  "1290:c4t": "() => __in.copyOn",
  "1534:R9s": "() => __in.gates.watchRail",
  "1534:r6r": "() => __in.gates.typeCreateOn === true",
  "1290:W0e": "() => __in.thumbnailOn",
  "720:Elr": "() => __in.republishInlineOn",
  "720:Qie": "() => __in.coworkHost",
  "508:de": "() => __state",
  "57:f": "__lazy",
  "49:t": "() => {}",
  "1525:QZl": "() => \"\"",
  "1534:qe": "() => ({ safeParse: () => ({ success: true }) })",
  "1000:zln": "(x) => x",
  "1000:Wmt": "\"w\"",
  "49:_": "(x) => x",
  // zod
  "56:n": "__z.string", "56:P": "__z.boolean", "56:B": "__z.enum", "56:C": "__z.number", "56:x": "__z.array",
  "56:Me": "__z.object", "56:ce": "__z.any", "56:Ce": "__z.record", "56:ct": "__z.union", "56:H": "__z.literal",
  "56:lu": "__z.preprocess", "56:Yw": "__z.null", "56:Dw": "__z.tuple",
};
const emitted = new Set();
const order = [];
const STACK = [];
// Who first reached each definition, for tracing why a definition is in.
export const PARENT = new Map();
// The definitions `build` replaces; another generator passes its own.
let stops = STOPS;
// What a free name of `chunk` becomes: its mangled definition (emitted on
// the way), a module stop's value, or `undefined` for a global.
async function refText(chunk, c, node, shorthand) {
  // A stop may replace a name a chunk imports from outside the bundle.
  const r = `${chunk}:${node.name}` in stops && !c.defs.has(node.name) ? { chunk, name: node.name } : await resolve(chunk, node.name);
  if (!r) return undefined; // global
  if (r.external) {
    // A module outside the bundle (`crypto`, `path`, …) is the runtime's: a
    // stop keyed `module:name` supplies it, or `module:*` the whole module.
    const key = `${r.chunk}:${r.name}`;
    const whole = `${r.chunk}:*`;
    const text = key in stops ? stops[key] : whole in stops ? (r.name === "*" ? stops[whole] : `${stops[whole]}.${r.name}`) : undefined;
    if (text === undefined) throw new Error(`external ${key} from ${STACK.join(" > ")}`);
    const ext = `x_${String(r.chunk).replace(/\W/g, "_")}_${r.name === "*" ? "all" : r.name}`;
    if (!emitted.has(key)) {
      emitted.add(key);
      order.push(`var ${ext} = ${text};`);
    }
    return shorthand ? `${node.name}: ${ext}` : ext;
  }
  await emit(r.chunk, r.name);
  return shorthand ? `${node.name}: ${mangle(r.chunk, r.name)}` : mangle(r.chunk, r.name);
}
async function emit(chunk, name) {
  const key = `${chunk}:${name}`;
  if (emitted.has(key)) return;
  emitted.add(key);
  PARENT.set(key, STACK.at(-1));
  if (key in stops) { order.push(`var ${mangle(chunk, name)} = ${stops[key]};`); return; }
  STACK.push(key);
  try {
  const c = await load(chunk);
  const d = c.defs.get(name);
  if (!d) throw new Error("no def " + key);
  const refs = [];
  freeIds(d.node, refs);
  const reps = [];
  for (const { node, shorthand } of refs) {
    const text = await refText(chunk, c, node, shorthand);
    if (text !== undefined) reps.push({ start: node.start, end: node.end, text });
  }
  let src = d.src;
  const base = d.node.start;
  reps.sort((a, b) => b.start - a.start);
  for (const rp of reps) src = src.slice(0, rp.start - base) + rp.text + src.slice(rp.end - base);
  if (d.kind === "fn") {
    // rename the declaration's own id
    const id = name.replace(/\$/g, "\\$");
    src = src.replace(new RegExp(`^(async\\s+)?function(\\*?)\\s+${id}\\(`), (m, a, s) => `${a ?? ""}function${s} ${mangle(chunk, name)}(`);
    // a class keeps its own name inside its body, where it refers to itself
    src = src.replace(new RegExp(`^class\\s+${id}(?=[\\s{])`), `var ${mangle(chunk, name)} = class ${name}`);
    order.push(src);
  } else {
    // declarator "name = init"
    if (!d.node.init) { order.push(`var ${mangle(chunk, name)};`); return; }
    const init = src.slice(d.node.init.start - base);
    order.push(`var ${mangle(chunk, name)} = ${init};`);
  }
  } finally { STACK.pop(); }
}
export async function build(roots, replaced = STOPS) {
  stops = replaced;
  for (const [chunk, name] of roots) await emit(chunk, name);
  // A walk that meets a cycle can emit a subclass before its base; a class
  // declaration is not hoisted, so each one moves after the class it extends.
  const heritage = /^var (c\d+_[\w$]+) = class [\w$]+ extends (c\d+_[\w$]+)[\s{]/;
  for (let moved = true; moved; ) {
    moved = false;
    const at = new Map(order.map((src, i) => [src.match(/^(?:class|function|var) (c\d+_[\w$]+)/)?.[1], i]));
    for (let i = 0; i < order.length; i++) {
      const base = order[i].match(heritage)?.[2];
      const j = base === undefined ? undefined : at.get(base);
      if (j !== undefined && j > i) {
        order.splice(j + 1, 0, order[i]);
        order.splice(i, 1);
        moved = true;
        break;
      }
    }
  }
  return order;
}
export async function emitMethod(chunk, obj, meth, fname) {
  const c = await load(chunk);
  const d = c.defs.get(obj);
  const props = d.node.init.properties ?? d.node.init.arguments?.[0]?.properties;
  const m = props.find((p) => p.key && (p.key.name ?? p.key.value) === meth);
  const refs = [];
  freeIds(m, refs);
  const reps = [];
  for (const { node, shorthand } of refs) {
    const r = await resolve(chunk, node.name);
    if (!r) continue;
    if (r.external) throw new Error(`external ${r.chunk}:${r.name}`);
    reps.push({ start: node.start, end: node.end, text: shorthand ? `${node.name}: ${mangle(r.chunk, r.name)}` : mangle(r.chunk, r.name) });
    await emit(r.chunk, r.name);
  }
  let src = c.src.slice(m.body.start, m.body.end);
  const base = m.body.start;
  reps.sort((a, b) => b.start - a.start);
  for (const rp of reps) src = src.slice(0, rp.start - base) + rp.text + src.slice(rp.end - base);
  order.push(`function ${fname}() ${src}`);
}

// One method of an object definition as a function of its own, keeping its
// parameters and `async`: only what that method reaches is emitted.
export async function emitMethodFn(chunk, obj, meth, fname) {
  const c = await load(chunk);
  const d = c.defs.get(obj);
  if (!d) throw new Error(`no def ${chunk}:${obj}`);
  const props = d.node.init.properties ?? d.node.init.arguments?.[0]?.properties;
  const m = props.find((p) => p.key && (p.key.name ?? p.key.value) === meth);
  if (!m) throw new Error(`no method ${chunk}:${obj}.${meth}`);
  const refs = [];
  freeIds(m, refs);
  const reps = [];
  STACK.push(`${chunk}:${obj}.${meth}`);
  try {
    for (const { node, shorthand } of refs) {
      const text = await refText(chunk, c, node, shorthand);
      if (text !== undefined) reps.push({ start: node.start, end: node.end, text });
    }
  } finally {
    STACK.pop();
  }
  const cut = (from, to) => {
    let src = c.src.slice(from, to);
    for (const rp of reps.filter((rp) => rp.start >= from && rp.end <= to).sort((a, b) => b.start - a.start))
      src = src.slice(0, rp.start - from) + rp.text + src.slice(rp.end - from);
    return src;
  };
  const params = m.params.length > 0 ? cut(m.params[0].start, m.params[m.params.length - 1].end) : "";
  order.push(`${m.async ? "async " : ""}function ${fname}(${params}) ${cut(m.body.start, m.body.end)}`);
}
if (import.meta.main) {
  await emitMethod(3199, "ra", "prompt", "__legacyPrompt");
  await build([[1534, "b4"], [1534, "g4e"]]);
  const shim = fs.readFileSync(new URL("./shim.js", import.meta.url), "utf8");
  const text = "// Generated from the Claude Code 2.1.337 bundle by assets/artifact/tool_def_gen/gen.mjs\n// (scripts/probe_artifact_tool.py --regen); edit the generator, not this file.\n" + shim + "\n" + order.join("\n") + `
globalThis.artifactToolDefinition = function (input) {
  __in = input; __state = { frozenArtifactTypes: { typeCreateOn: input.gates.typeCreateOn } };
  const description = __legacyPrompt();
  const schema = c1534_b4();
  return JSON.stringify({ description, input_schema: __z.toJSONSchema(schema) });
};
`;
  fs.writeFileSync(process.argv[2], text);
  console.log("defs", order.length, "bytes", text.length);
}
