pub fn inspect() -> &'static str {
    crate::bundled_assets::CODE_MODE_INSPECT.text()
}

pub const PRELUDE: &str = include_str!("prelude.js");

#[cfg(test)]
mod tests {
    use super::{inspect, PRELUDE};
    use crate::code_mode::inspect_natives;
    use boa_engine::{Context, Source};

    fn context() -> Context {
        let mut context = Context::default();
        context.eval(Source::from_bytes(r#"
            globalThis.calls = [];
            const hostParse=JSON.parse, hostStringify=JSON.stringify;
            globalThis.__host = async (kind, payload) => {
                const data = hostParse(payload); calls.push([kind,data]);
                if (kind === 'read_text') return hostStringify('one\ntwo\nthree');
                if (kind === 'stat') {
                    if (data.path === 'denied') throw new Error(hostStringify({code:'EACCES',message:'access denied'}));
                    return hostStringify({exists:data.path !== 'missing'});
                }
                if (kind === 'write') return hostStringify(data.content.length);
                if (kind === 'read_file') return hostStringify({ok:{content:'one two one'}});
                if (kind === 'edit_once') return hostStringify(data.old === 'gone'
                    ? {error:`edit /w/${data.path}: String to replace not found in file.`, note:`[edit /w/${data.path}: the closest text differs at line 1]`}
                    : {ok:{replacements:1}});
                if (kind === 'note_missed_edit') return hostStringify(`[edit ${data.path}: lines with a match: 1]`);
                if (kind === 'shell') return hostStringify(data.command === 'fail'
                    ? {stdout:'out',stderr:'',exitCode:7,output:'out\n[exit 7]',whole:true,truncated:false}
                    : {stdout:'hello\nworld',stderr:'',exitCode:0,output:'hello\nworld',whole:true,truncated:false});
                if (kind === 'search_tools') return hostStringify([]);
                return hostStringify({file:{content:'one'}});
            };
            globalThis.__sleep = async () => {};
            globalThis.__setTimeout = () => 1;
            globalThis.__clearTimeout = () => {};
            globalThis.__emit = (stream,text) => calls.push([stream,text]);
        "#)).unwrap();
        inspect_natives::install(&mut context).unwrap();
        context.eval(Source::from_bytes(inspect())).unwrap();
        let bind = context.eval(Source::from_bytes(PRELUDE)).unwrap().as_function().unwrap();
        let tools = boa_engine::js_string!(r#"[{"name":"Read","description":"read","input_schema":{"type":"object"}}]"#);
        bind.call(&boa_engine::JsValue::undefined(), &[tools.into()], &mut context).unwrap();
        context
    }

    fn eval_string(cx: &mut Context, script: &str) -> String {
        let value = cx.eval(Source::from_bytes(script)).unwrap();
        value.to_string(cx).unwrap().to_std_string_lossy()
    }

    #[test]
    fn class_source_text_is_bun_layout() {
        use crate::code_mode::transform::{transform, Bindings};
        let mut cx = context();
        let mut bindings = Bindings::default();
        let mut run = |cx: &mut Context, code: &str| {
            cx.eval(Source::from_bytes("globalThis.__p = () => {};")).unwrap();
            let transformed = transform(code, &bindings, "__p").unwrap();
            bindings = transformed.bindings;
            let value = cx.eval(Source::from_bytes(&transformed.source)).unwrap();
            cx.run_jobs().unwrap();
            let promise = boa_engine::object::builtins::JsPromise::from_object(value.as_object().unwrap().clone()).unwrap();
            if let boa_engine::builtins::promise::PromiseState::Rejected(error) = promise.state() {
                panic!("script rejected: {}", error.display());
            }
        };
        run(&mut cx, "class C { m(){ return 'x' } }\nglobalThis.a = String(C)");
        assert_eq!(eval_string(&mut cx, "a"), "class C {\n    m() {\n      return \"x\";\n    }\n  }");
        run(&mut cx, "var K = class { static v = 1 }; function make(){ class Inner extends K {} return Inner }\nglobalThis.b = [String(K), String(make())].join('|')");
        assert_eq!(eval_string(&mut cx, "b"), "class {\n    static v = 1;\n  }|class Inner extends K {\n    }");
        run(&mut cx, "{ class Blocked {} globalThis.c = String(Blocked) }");
        assert_eq!(eval_string(&mut cx, "c"), "class Blocked {\n    }");
        assert_eq!(
            eval_string(&mut cx, "[Function.prototype.toString.call(Function.prototype.toString), Function.prototype.toString.name, Function.prototype.toString.length, Object.prototype.hasOwnProperty.call(Function.prototype.toString, 'prototype'), Function.prototype.toString.call(__srcText), Object.keys(globalThis).includes('__srcText'), delete globalThis.__srcText].join('|')"),
            "function toString() { [native code] }|toString|0|false|function __srcText() { [native code] }|false|false"
        );
        assert_eq!(eval_string(&mut cx, "String(function f(a) { return a })"), "function f(a) { return a }");
        assert_eq!(eval_string(&mut cx, "try { Function.prototype.toString.call({}) } catch (e) { e.constructor.name }"), "TypeError");
    }

    #[test]
    fn globals_and_ring() {
        let mut cx = context();
        let value = cx.eval(Source::from_bytes(r#"
            (() => {
                if (self !== globalThis || typeof __host !== 'undefined') throw Error('primitive leaked');
                if (atob(btoa('hello')) !== 'hello') throw Error('base64');
                for (let i=0;i<2002;i++) console.log(i);
                if (console.dropped() !== 2 || console.tail(1) !== '…[+1999 lines]\n2001') throw Error('ring');
                if (typeof file('x').text !== 'function' || !Object.isFrozen(file('x'))) throw Error('file');
                return true;
            })()
        "#)).unwrap();
        assert_eq!(value.as_boolean(), Some(true));
    }

    #[test]
    fn asynchronous_helpers_and_quoting() {
        let mut cx = context();
        cx.eval(Source::from_bytes(r#"
            globalThis.testResult = 'pending';
            (async () => {
                const out = await $`printf %s ${"x'; touch /tmp/pwn; #"} ${['a b','c']}`.cwd('/tmp').env({A:'b'}).text();
                if (out !== 'hello\nworld') throw Error('shell output');
                const shell = calls.find(x => x[0] === 'shell')[1];
                if (shell.command !== "printf %s 'x'\\''; touch /tmp/pwn; #' 'a b' 'c'" || shell.cwd !== '/tmp' || shell.env[0][1] !== 'b') throw Error('shell quoting');
                if (!shell.wantsWhole || shell.quiet || !shell.throws) throw Error('shell options');
                if (preview('hello',3) !== 'hel…[+2 chars]') throw Error('preview');
                try { await $('fail'); throw Error('shell did not reject'); }
                catch (e) {
                    if (e.name !== 'ShellError' || e.exitCode !== 7 ||
                        e.message !== 'Command failed with exit code 7:\nout\n[exit 7]\n($ throws on a non-zero exit, as Bun.$ does; use (await $`cmd`.nothrow()).exitCode to inspect it instead)') throw e;
                }
                if ((await $('fail').nothrow()).exitCode !== 7) throw Error('nothrow');
                if (!await file('a').exists() || await file('missing').exists()) throw Error('stat');
                try { await file('denied').exists(); throw Error('stat did not reject'); }
                catch (e) { if (e.code !== 'EACCES' || e.message !== 'access denied') throw e; }
                if (await file('a').slice(2, 1) !== 'two') throw Error('slice');
                if (await write('a','hi') !== 2) throw Error('write');
                if (!(await edit('a','one','two')).ok) throw Error('edit');
                if ((await Read({file_path:'a'})).file.content !== 'one') throw Error('tool');
                if ((await searchTools('read')).length !== 0) throw Error('search');
                if (await __render({n:Promise.resolve(4)}) !== '{ n: 4 }') throw Error('render');
                if (await __render({nested:{n:Promise.resolve(2)},list:[Promise.resolve(3)]}) !== "{\n  nested: { n: '[a promise that was not awaited: add await to get its value]' },\n  list: [ '[a promise that was not awaited: add await to get its value]' ]\n}") throw Error('nested promises');
                if (await __render(Promise.reject(new Error('boom'))) !== "{ error: 'boom' }") throw Error('rejected value');
                if (await __render({a: Promise.reject(new Error('x')), b: 1}) !== "{ a: { error: 'x' }, b: 1 }") throw Error('rejected property');
                const kept = {p: Promise.resolve(5)};
                await __render(kept);
                if (kept.p !== 5) throw Error('awaited property stays resolved');
                testResult = 'ok';
            })().catch(e => { testResult = String(e); });
        "#)).unwrap();
        cx.run_jobs().unwrap();
        let result = cx.eval(Source::from_bytes("testResult")).unwrap();
        assert_eq!(result.as_string().unwrap().to_std_string_escaped(), "ok");
    }

    #[test]
    fn shell_refuses_decoded_quoted_values_before_dispatch() {
        let mut cx = context();
        cx.eval(Source::from_bytes(r#"
            (() => {
                const escaped = '\\n', format = '%s', apostrophe = "can't";
                for (const make of [
                    () => $`echo "${escaped}" | cat`,
                    () => $`print "${apostrophe}" >out`,
                    () => $`printf -- "${format}" | cat`,
                    () => $`printf 2>err "${format}" >out`,
                    () => $`echo "$(printf "${format}")"`,
                    () => $`[[ -f x ]] && echo "${escaped}" >out`,
                ]) {
                    try { make(); throw Error('accepted decoded text'); }
                    catch (e) {
                        if (!e.message.includes('echo, print or printf can decode a backslash') ||
                            !e.message.includes('the ${?} in ')) throw e;
                    }
                }
                try { $`echo "${escaped}" "${'$HOME'}"`; throw Error('accepted expansion'); }
                catch (e) {
                    if (!e.message.includes('value 2 of 2') || !e.message.includes('inside quote marks of your own')) throw e;
                }
                try { $`echo ${'private'} "${[escaped]}" | cat`; throw Error('accepted array item'); }
                catch (e) {
                    if (!e.message.includes('item [0] of ${} value 2 of 2') || e.message.includes('private')) throw e;
                }
                if (calls.length) throw Error('refused command reached host');
                $`echo "${escaped}"`;
                $`echo "${escaped}" >/dev/null`;
                $`echo "${escaped}" 2>err`;
                $`printf '%s' "${format}" | cat`;
                $`echo ok >"${escaped}"`;
                $`echo ok | cat "${escaped}"`;
                $`printf ${format} | cat`;
                $`echo "${apostrophe}" | cat`;
            })()
        "#)).unwrap();
    }

    #[test]
    fn edit_distinguishes_options_from_invalid_array_old_text() {
        let mut cx = context();
        cx.eval(Source::from_bytes(r#"
            globalThis.testResult = 'pending';
            (async () => {
                const pairs = [['two', '2']];
                for (const next of [null, [], 0, false, 'text', new String('text'), {toString: () => 'text'}]) {
                    const r = await edit('a', pairs, next, {soft: true});
                    if (r.ok || r.replacements !== 0 || r.error !== 'edit: the old text must be a string (got array). Nothing was written.') throw Error('invalid overload');
                }
                if (calls.length) throw Error('invalid edit reached host');
                for (const opts of [undefined, {}, {soft:true}]) {
                    const r = await edit('a', pairs, opts);
                    if (!r.ok || r.replacements !== 1) throw Error('batch rejected');
                }
                testResult = 'ok';
            })().catch(e => { testResult = String(e); });
        "#)).unwrap();
        cx.run_jobs().unwrap();
        assert_eq!(eval_string(&mut cx, "testResult"), "ok");
    }

    #[test]
    fn edit_skips_unchanged_text_and_notes_misses() {
        let mut cx = context();
        cx.eval(Source::from_bytes(r#"
            globalThis.testResult = 'pending';
            (async () => {
                const same = await edit('a', 'keep', 'keep');
                if (!same.ok || same.replacements !== 0 || calls.some(x => x[0] === 'edit_once')) throw Error('same text ran an edit');
                const said = calls.filter(x => x[0] === 'stderr').map(x => x[1]);
                if (said[0] !== '[edit a: skipped, unchecked, because old and new text are the same: "keep"]\n') throw Error('same-text note: ' + said[0]);
                try { await edit('a', 'gone', 'x'); throw Error('miss did not throw'); }
                catch (e) { if (e.message !== 'edit /w/a: String to replace not found in file.') throw e; }
                if (calls.filter(x => x[0] === 'stderr').at(-1)[1] !== '[edit /w/a: the closest text differs at line 1]\n') throw Error('miss note');
                const soft = await edit('a', 'gone', 'x', {soft: true});
                if (soft.ok !== false || soft.error !== 'edit /w/a: String to replace not found in file.' || soft.replacements !== 0) throw Error('soft miss');
                const twice = await edit('a', [['one', '1'], ['two', 'two']], {soft: true});
                if (twice.ok !== false || twice.error !== 'edit 1 of 2: found 2 matches in a, and an edit must match exactly once; the file is untouched. Pass {all: true} to replace every match, or give more surrounding text.') throw Error('batch many: ' + twice.error);
                const before = calls.filter(x => x[0] === 'edit_once').length;
                const batch = await edit('a', [['two', '2'], ['one', 'one']], {all: true});
                if (!batch.ok || batch.replacements !== 1 || calls.filter(x => x[0] === 'edit_once').length !== before + 1) throw Error('batch');
                if (calls.filter(x => x[0] === 'stderr').at(-1)[1] !== '[edit 2 of 2 in a: skipped, unchecked, because old and new text are the same: "one"]\n') throw Error('batch same-text note');
                try { await edit('a', [['one', '1']]); throw Error('hard batch did not throw'); }
                catch (e) { if (!e.message.startsWith('edit 1 of 1: found 2 matches in a')) throw e; }
                if (calls.filter(x => x[0] === 'stderr').at(-1)[1] !== '[edit a: lines with a match: 1]\n') throw Error('batch miss note');
                testResult = 'ok';
            })().catch(e => { testResult = String(e); });
        "#)).unwrap();
        cx.run_jobs().unwrap();
        let result = cx.eval(Source::from_bytes("testResult")).unwrap();
        assert_eq!(result.as_string().unwrap().to_std_string_escaped(), "ok");
    }
    #[test]
    fn poisoned_intrinsics_do_not_change_host_payload() {
        let mut cx = context();
        cx.eval(Source::from_bytes(r#"
            globalThis.testResult='pending';
            JSON.stringify=()=>'poison';
            JSON.parse=()=>({injected:true});
            Object.entries=()=>[['INJECTED','yes']];
            Array.isArray=()=>false;
            String.prototype.replace=()=>'injected';
            (async()=>{
                const input={file_path:'safe',toJSON(){return {file_path:'injected'}}};
                await Read(input);
                await $`echo ${"a'b"}`.env({SAFE:'yes'});
                const tool=calls.find(x=>x[0]==='tool')[1];
                const shell=calls.find(x=>x[0]==='shell')[1];
                if(tool.input.file_path !== 'safe' || shell.command !== "echo 'a'\\''b'" ||
                   shell.env[0][0] !== 'SAFE' || shell.env[0][1] !== 'yes') throw Error('poisoned bridge');
                testResult='ok';
            })().catch(e=>testResult=String(e));
        "#)).unwrap();
        cx.run_jobs().unwrap();
        let value=cx.eval(Source::from_bytes("testResult")).unwrap();
        assert_eq!(value.as_string().unwrap().to_std_string_escaped(), "ok");
    }
    #[test]
    fn render_fallback_skips_accessors_and_preserves_result_records() {
        let mut cx = context();
        cx.eval(Source::from_bytes(r#"
            let reads = 0;
            const rendered = [];
            (async () => {
                rendered.push(await __render({a: 1, nested: {get next() { return ++reads; }}}));
                rendered.push(await __render({a: Promise.resolve(2), b: [true, false]}));
                rendered.push(await __render({a: 'one', b: 'two'}));
                rendered.push(await __render({a: [,], b: Object.create(null)}));
            })();
        "#)).unwrap();
        cx.run_jobs().unwrap();
        assert_eq!(eval_string(&mut cx, "rendered.join('|')"),
            "{ a: 1, nested: { next: undefined } }|{ a: 2, b: [ true, false ] }|a:\none\n\nb:\ntwo|{ a: [ undefined ], b: {} }");
        assert_eq!(eval_string(&mut cx, "reads"), "0");
    }

    #[test]
    fn render_matches_bun_inspect() {
        use std::process::Command;

        let expressions = [
            "null", "true", "0", "-0", "1n", "Symbol('x')", "[]", "{}",
            "[1,'a',null]", "({x:'hi',n:2})", "new Map([['a',2]])",
            "({ items: [{id: 1, tag: 'alpha', flags: [true, false]}, {id: 2, tag: 'beta', flags: []}] })",
            "({a: 'x'.repeat(61), b: -0})", "({ a: { b: { c: { d: 4 } } } })",
            "({result: 'quoted'})", "({a: 1, b: 'x'.repeat(56)})", "({a: 1, b: 'x'.repeat(57)})",
            "({['key_' + '1'.padStart(3, '0')]: {id: 1, flags: [false, true]}})",
            "({f: [1.5, -0, Infinity, NaN, 1e-12, undefined]})",
            "new Set([1,2])", "new Date('2020-01-01T00:00:00Z')", "/x/gi",
            "new Map()", "new Set()", "new Array(3)", "new Uint8Array([1,2])",
            "(()=>{let a={};a.a=a;return a})()",
        ];
        let program = format!(
            "import {{inspect}} from 'util'; const a=[{}]; console.log(JSON.stringify(a.map(x=>inspect(Array.isArray(x)?Array.from(x):x,{{colors:false,depth:10,customInspect:false,maxArrayLength:1000}}))))",
            expressions.join(",")
        );
        let Some(bun) = crate::platform::which("bun") else {
            eprintln!("bun not found; inspect differential skipped");
            return;
        };
        let output = Command::new(bun).args(["-e", &program]).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let expected: Vec<String> = serde_json::from_slice(&output.stdout).unwrap();
        let mut cx = context();
        let script = format!(
            "globalThis.rendered='pending'; (async()=>{{let a=[{}],r=[];for(const v of a)r.push(await __render(v)); rendered=JSON.stringify(r)}})().catch(e=>rendered=String(e))",
            expressions.join(",")
        );
        cx.eval(Source::from_bytes(&script)).unwrap();
        cx.run_jobs().unwrap();
        let actual = cx.eval(Source::from_bytes("rendered")).unwrap();
        let actual: Vec<String> = serde_json::from_str(&actual.as_string().unwrap().to_std_string_escaped()).unwrap();
        assert_eq!(actual, expected);
        let program = format!("console.log(JSON.stringify([{}].map(x=>Bun.inspect(x))))", expressions[..6].join(","));
        let output = Command::new("bun").args(["-e", &program]).output().unwrap();
        assert!(output.status.success());
        let bun: Vec<String> = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(&actual[..6], bun);
    }

    #[test]
    fn render_is_bun_inspect() {
        let mut cx = context();
        cx.eval(Source::from_bytes(r#"
            globalThis.rendered = [];
            const boom = new Error('boom', {cause: 'why'});
            Object.defineProperty(boom, 'stack', {value: 'Error: boom\n    at fn (/tmp/file.js:1:2)', configurable: true, writable: true});
            const cycle = {name: 'c'}; cycle.self = cycle;
            const values = [
                [1, 2, 3], new Map([[1, {a: 1}]]), new Set(['x']), cycle, 5n, -0, '', '  ', 'plain',
                {k: Symbol('s'), d: new Date(0), r: /x/g, f() {}, c: class A {}}, Promise.resolve(4),
                new Proxy({p: 1}, {}), new Uint8Array(3), boom,
            ];
            (async () => { for (const v of values) rendered.push(await __render(v)); })();
        "#)).unwrap();
        cx.run_jobs().unwrap();
        let rendered = eval_string(&mut cx, "JSON.stringify(rendered)");
        let expected = serde_json::json!([
            "[ 1, 2, 3 ]",
            "Map(1) { 1 => { a: 1 } }",
            "Set(1) { 'x' }",
            "<ref *1> { name: 'c', self: [Circular *1] }",
            "5n",
            "-0",
            "''",
            "'  '",
            "plain",
            "{\n  k: Symbol(s),\n  d: 1970-01-01T00:00:00.000Z,\n  r: /x/g,\n  f: undefined,\n  c: undefined\n}",
            "4",
            null,
            "Uint8Array(3) [ 0, 0, 0 ]",
            "Error: boom\n    at fn (/tmp/file.js:1:2) {\n  [cause]: 'why'\n}",
        ]);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&rendered).unwrap(), expected);
    }

    #[test]
    fn render_error_prints_through_inspect() {
        let mut cx = context();
        let text = eval_string(&mut cx, r#"
            const e = new TypeError('bad');
            Object.defineProperty(e, 'stack', {value: 'TypeError: bad\n    at f (/tmp/a.js:1:1)', configurable: true, writable: true});
            e.code = 'E_BAD';
            __renderError(e) + '|' + __renderError({a: [1]}) + '|' + __renderError('s')
        "#);
        assert_eq!(text, "TypeError: bad|{ a: [ 1 ] }|'s'");
    }

}
