// The bundle-chunk resolver `gen.mjs` walks: each chunk's top-level
// definitions, imports and exports, and the free identifiers of a definition.
// Chunks and their name index come from `ARTIFACT_CHUNKS` (written by
// `scripts/probe_artifact_tool.py --regen`); the parser is prettier's babel
// plugin, from `PRETTIER_BABEL`.
import fs from "fs";
const babel = await import(process.env.PRETTIER_BABEL);
const CHUNKS = process.env.ARTIFACT_CHUNKS;
const name2idx = JSON.parse(fs.readFileSync(`${CHUNKS}/name2idx.json`, "utf8"));
const cache = new Map();
export async function load(i) {
  if (cache.has(i)) return cache.get(i);
  const src = fs.readFileSync(`${CHUNKS}/c${i}.js`, "utf8");
  const ast = await babel.parsers.babel.parse(src, {});
  const defs = new Map(); // local name -> {node, src}
  const imports = new Map(); // local -> {chunk, imported}
  const exportsMap = new Map(); // exported -> local
  for (const st of ast.program.body) {
    if (st.type === "ImportDeclaration") {
      const m = st.source.value.match(/chunk-\w+/);
      for (const sp of st.specifiers) if (sp.type === "ImportSpecifier") imports.set(sp.local.name, { chunk: m ? name2idx[m[0]] : st.source.value, imported: sp.imported.name ?? sp.imported.value });
      else if (sp.type==="ImportDefaultSpecifier"||sp.type==="ImportNamespaceSpecifier") imports.set(sp.local.name, {chunk: st.source.value, imported: "*"});
    } else if (st.type === "FunctionDeclaration" || st.type === "ClassDeclaration") {
      defs.set(st.id.name, { node: st, src: src.slice(st.start, st.end), kind: "fn" });
    } else if (st.type === "VariableDeclaration") {
      for (const d of st.declarations) if (d.id.type === "Identifier") defs.set(d.id.name, { node: d, src: src.slice(d.start, d.end), kind: "var" });
    } else if (st.type === "ExportNamedDeclaration") {
      for (const sp of st.specifiers) exportsMap.set(sp.exported.name ?? sp.exported.value, sp.local.name);
    }
  }
  const r = { src, ast, defs, imports, exportsMap };
  cache.set(i, r);
  return r;
}
function patternNames(p, out) {
  if (!p) return;
  switch (p.type) {
    case "Identifier": out.add(p.name); break;
    case "ObjectPattern": for (const pr of p.properties) patternNames(pr.type === "RestElement" ? pr.argument : pr.value, out); break;
    case "ArrayPattern": for (const el of p.elements) patternNames(el, out); break;
    case "RestElement": patternNames(p.argument, out); break;
    case "AssignmentPattern": patternNames(p.left, out); break;
  }
}
function hoisted(body, out) {
  // var + function declarations within a function body, not crossing nested functions
  const visit = (n) => {
    if (!n || typeof n.type !== "string") return;
    if (n.type === "VariableDeclaration" && n.kind === "var") for (const d of n.declarations) patternNames(d.id, out);
    if (n.type === "FunctionDeclaration") { if (n.id) out.add(n.id.name); return; }
    if (n.type === "FunctionExpression" || n.type === "ArrowFunctionExpression" || n.type==="ObjectMethod" || n.type==="ClassMethod") return;
    for (const k of Object.keys(n)) { if (k==="loc") continue; const v=n[k]; if (Array.isArray(v)) v.forEach(visit); else if (v && typeof v.type==="string") visit(v); }
  };
  visit(body);
}
function blockLex(stmts, out) {
  for (const st of stmts) {
    if (st.type === "VariableDeclaration" && st.kind !== "var") for (const d of st.declarations) patternNames(d.id, out);
    if (st.type === "ClassDeclaration" && st.id) out.add(st.id.name);
    if (st.type === "FunctionDeclaration" && st.id) out.add(st.id.name);
  }
}
export function freeIds(root, nodesOut) {
  const out = new Set();
  const visit = (n, parent, key, scope) => {
    if (!n || typeof n.type !== "string") return;
    const isFn = n.type === "FunctionDeclaration" || n.type === "FunctionExpression" || n.type === "ArrowFunctionExpression" || n.type === "ObjectMethod" || n.type === "ClassMethod" || n.type==="ClassPrivateMethod";
    if (isFn) {
      const s = new Set(scope);
      for (const p of n.params) patternNames(p, s);
      if (n.type === "FunctionExpression" && n.id) s.add(n.id.name);
      hoisted(n.body, s);
      if (n.body && n.body.type === "BlockStatement") blockLex(n.body.body, s);
      if (n.type==="ObjectMethod"||n.type==="ClassMethod") { if (n.computed) visit(n.key, n, "key", scope); }
      for (const p of n.params) visit(p, n, "params", s);
      visit(n.body, n, "body", s);
      return;
    }
    if (n.type === "BlockStatement" || n.type === "Program" || n.type==="StaticBlock") {
      const s = new Set(scope); blockLex(n.body, s);
      for (const c of n.body) visit(c, n, "body", s);
      return;
    }
    if (n.type === "ForStatement" || n.type === "ForInStatement" || n.type === "ForOfStatement") {
      const s = new Set(scope);
      const init = n.init ?? n.left;
      if (init && init.type === "VariableDeclaration") for (const d of init.declarations) patternNames(d.id, s);
      for (const k of ["init","left","test","update","right","body"]) if (n[k]) visit(n[k], n, k, s);
      return;
    }
    if (n.type === "CatchClause") { const s = new Set(scope); patternNames(n.param, s); visit(n.body, n, "body", s); return; }
    if (n.type === "SwitchStatement") { const s=new Set(scope); for (const c of n.cases) blockLex(c.consequent, s); visit(n.discriminant,n,"d",s); for (const c of n.cases){ if(c.test) visit(c.test,c,"test",s); for (const x of c.consequent) visit(x,c,"c",s);} return; }
    if (n.type === "ClassExpression" || n.type === "ClassDeclaration") { const s=new Set(scope); if (n.id) s.add(n.id.name); if (n.superClass) visit(n.superClass,n,"superClass",scope); visit(n.body,n,"body",s); return; }
    if (n.type === "Identifier") {
      if (parent && parent.type === "PrivateName") return;
      if (parent && (parent.type === "MemberExpression" || parent.type === "OptionalMemberExpression") && key === "property" && !parent.computed) return;
      if (parent && (parent.type === "ObjectProperty" || parent.type==="ClassProperty" || parent.type==="ClassMethod") && key === "key" && !parent.computed) return;
      if (parent && (parent.type === "LabeledStatement" || parent.type==="BreakStatement" || parent.type==="ContinueStatement")) return;
      if (!scope.has(n.name)) { out.add(n.name); if (nodesOut) nodesOut.push({ node: n, shorthand: !!(parent && parent.type === "ObjectProperty" && parent.shorthand && key === "value") }); }
      return;
    }
    if (n.type === "VariableDeclarator") { visit(n.init, n, "init", scope); if (n.id.type !== "Identifier") visit(n.id, n, "id", scope); return; }
    for (const k of Object.keys(n)) {
      if (k === "loc" || k === "start" || k === "end" || k === "extra") continue;
      const v = n[k];
      if (Array.isArray(v)) v.forEach((c) => visit(c, n, k, scope));
      else if (v && typeof v.type === "string") visit(v, n, k, scope);
    }
  };
  if (root.type === "VariableDeclarator") visit(root.init, root, "init", new Set());
  else visit(root, null, null, new Set());
  return out;
}
export async function resolve(i, name) {
  const c = await load(i);
  if (c.defs.has(name)) return { chunk: i, name };
  if (c.imports.has(name)) {
    const im = c.imports.get(name);
    if (typeof im.chunk !== "number") return { chunk: im.chunk, name: im.imported, external: true };
    const t = await load(im.chunk);
    const local = t.exportsMap.get(im.imported) ?? im.imported;
    return resolve(im.chunk, local);
  }
  return null; // global or param
}
