'use strict';

const fs = require('node:fs');
const posix = require('node:path').posix;
const { gunzipSync } = require('node:zlib');
const input = fs.readFileSync(0);
const assetEnd = 4 + input.readUInt32BE(0);
const raw = input.subarray(4, assetEnd);
const { compiler, libs } = JSON.parse(raw[0] === 0x1f && raw[1] === 0x8b ? gunzipSync(raw) : raw);
const request = JSON.parse(input.subarray(assetEnd));
const answer = (body) => process.stdout.write(JSON.stringify(body));

if (process.memoryUsage().rss > request.limit) {
    answer({ kind: 'past-limit', limit: 'memory' });
} else {
    const loaded = { exports: {} };
    const builtin = (id) => {
        if (!require('node:module').isBuiltin(id)) throw new Error('Unexpected compiler dependency');
        return require(id);
    };
    // Only the vendored compiler is executed. Plugin source enters the CompilerHost below as text.
    new Function('module', 'exports', 'require', '__filename', '__dirname', compiler)(
        loaded, loaded.exports, builtin, '/compiler/typescript.js', '/compiler',
    );
    answer(typecheck(loaded.exports, request));
}

function typecheck(ts, { files, roots, leftOut, limit }) {
    const libRoot = '/compiler/lib';
    const project = '/mod';
    const typeRoot = `${project}/.claude-plugin/types`;
    const held = new Map();
    for (const [name, text] of Object.entries(libs)) held.set(`${libRoot}/${name}`, text);
    for (const [name, text] of Object.entries(files)) held.set(`${project}/${name}`, text);
    const dirs = new Map();
    for (const file of held.keys()) {
        for (let n = file, parent = posix.dirname(n); parent !== n; n = parent, parent = posix.dirname(n)) {
            if (!dirs.has(parent)) dirs.set(parent, new Set());
            if (n !== file) dirs.get(parent).add(n);
        }
    }
    const { options, errors } = ts.convertCompilerOptionsFromJson({
        target: 'es2023', lib: ['es2023'], module: 'esnext', moduleResolution: 'bundler',
        strict: true, noUncheckedIndexedAccess: true, noEmit: true, skipLibCheck: true,
        jsx: 'react', jsxFactory: 'h', jsxFragmentFactory: 'Fragment',
        typeRoots: [typeRoot],
        types: ['claude-code', 'claude-code-mcp'].filter((name) => held.has(`${typeRoot}/${name}/index.d.ts`)),
    }, project);
    const host = {
        fileExists: (path) => held.has(path),
        readFile: (path) => held.get(path),
        getSourceFile(path, target) {
            const text = held.get(path);
            return text === undefined ? undefined : ts.createSourceFile(path, text, target);
        },
        getDefaultLibFileName: () => `${libRoot}/${ts.getDefaultLibFileName(options)}`,
        getDefaultLibLocation: () => libRoot,
        getCurrentDirectory: () => project,
        getCanonicalFileName: (path) => path,
        useCaseSensitiveFileNames: () => true,
        directoryExists: (path) => dirs.has(path),
        getDirectories: (path) => Array.from(dirs.get(path) ?? []),
        getNewLine: () => '\n',
        writeFile: () => { throw new Error('Emission is not enabled'); },
    };
    const program = ts.createProgram({ rootNames: roots.map((path) => `${project}/${path}`), options, host });
    const diagnostics = ts.sortAndDeduplicateDiagnostics([...errors, ...ts.getPreEmitDiagnostics(program)]);
    if (process.memoryUsage().rss > limit) return { kind: 'past-limit', limit: 'memory' };
    const findings = diagnostics.map((diagnostic) => {
        const message = `${ts.DiagnosticCategory[diagnostic.category].toLowerCase()} TS${diagnostic.code}: ` +
            ts.flattenDiagnosticMessageText(diagnostic.messageText, '\n');
        if (diagnostic.file === undefined || diagnostic.start === undefined) return { message };
        const { line, character } = diagnostic.file.getLineAndCharacterOfPosition(diagnostic.start);
        return { at: { file: posix.relative(project, diagnostic.file.fileName), line: line + 1, column: character + 1 }, message };
    });
    return { kind: 'findings', findings, leftOut };
}
