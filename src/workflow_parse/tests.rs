use super::{check, instrument, report, script_body};

const CORPUS: &[(&str, &str, Option<&str>)] = &[
    ("ts-var-annotation", "export const meta = { name: 'x', description: 'd' }\nconst n: number = 1\nreturn n\n", Some("Unexpected token (2:7)")),
    ("ts-param-annotation", "export const meta = { name: 'x', description: 'd' }\nfunction f(a: string) { return a }\nreturn f('x')\n", Some("Unexpected token (2:12)")),
    ("ts-return-annotation", "export const meta = { name: 'x', description: 'd' }\nfunction f(a): string { return a }\n", Some("Unexpected token (2:13)")),
    ("ts-interface", "export const meta = { name: 'x', description: 'd' }\ninterface Foo { a: string }\n", Some("The keyword 'interface' is reserved (2:0)")),
    ("ts-type-alias", "export const meta = { name: 'x', description: 'd' }\ntype Foo = { a: string }\n", Some("Unexpected token (2:5)")),
    ("ts-generic-call", "export const meta = { name: 'x', description: 'd' }\nconst r = await agent<string>('p')\nreturn r\n", None),
    ("ts-generic-fn", "export const meta = { name: 'x', description: 'd' }\nfunction id<T>(x: T): T { return x }\n", Some("Unexpected token (2:11)")),
    ("ts-as-cast", "export const meta = { name: 'x', description: 'd' }\nconst y = args as string[]\n", Some("Unexpected token (2:15)")),
    ("ts-non-null", "export const meta = { name: 'x', description: 'd' }\nconst y = args!.foo\n", Some("Unexpected token (2:14)")),
    ("ts-enum", "export const meta = { name: 'x', description: 'd' }\nenum Color { Red, Green }\n", Some("The keyword 'enum' is reserved (2:0)")),
    ("ts-arrow-annotation", "export const meta = { name: 'x', description: 'd' }\nconst f = (x: number) => x\n", Some("Unexpected token (2:12)")),
    ("ts-optional-param", "export const meta = { name: 'x', description: 'd' }\nfunction f(x?) {}\n", Some("Unexpected token (2:12)")),
    ("ts-class-field-type", "export const meta = { name: 'x', description: 'd' }\nclass A { x: number = 1 }\n", Some("Unexpected token (2:11)")),
    ("ts-satisfies", "export const meta = { name: 'x', description: 'd' }\nconst o = {} satisfies object\n", Some("Unexpected token (2:13)")),
    ("unterminated-string", "export const meta = { name: 'x', description: 'd' }\nconst s = 'abc\nreturn s\n", Some("Unterminated string constant (2:10)")),
    ("unterminated-dq-string", "export const meta = { name: 'x', description: 'd' }\nlog(\"hello)\n", Some("Unterminated string constant (2:4)")),
    ("unterminated-template", "export const meta = { name: 'x', description: 'd' }\nconst s = `abc ${1}\n", Some("Unterminated template (2:19)")),
    ("unterminated-template-expr", "export const meta = { name: 'x', description: 'd' }\nconst s = `abc ${1\n", Some("Unexpected token (3:0)")),
    ("unterminated-regex", "export const meta = { name: 'x', description: 'd' }\nconst r = /abc\n", Some("Unterminated regular expression (2:11)")),
    ("unterminated-comment", "export const meta = { name: 'x', description: 'd' }\n/* never closed\nreturn 1\n", Some("Unterminated comment (2:0)")),
    ("missing-close-brace", "export const meta = { name: 'x', description: 'd' }\nif (true) {\n  log('x')\n", Some("Unexpected token (4:0)")),
    ("extra-close-brace", "export const meta = { name: 'x', description: 'd' }\nlog('x')\n}\n", Some("Unexpected token (3:0)")),
    ("missing-close-paren", "export const meta = { name: 'x', description: 'd' }\nlog('x'\nreturn 1\n", Some("Unexpected token (3:0)")),
    ("missing-comma-object", "export const meta = { name: 'x', description: 'd' }\nconst o = { a: 1\n b: 2 }\n", Some("Unexpected token (3:1)")),
    ("missing-comma-array", "export const meta = { name: 'x', description: 'd' }\nconst a = [1 2]\n", Some("Unexpected token (2:13)")),
    ("bad-hex-escape", "export const meta = { name: 'x', description: 'd' }\nconst s = '\\x4g'\n", Some("Bad character escape sequence (2:13)")),
    ("bad-unicode-escape", "export const meta = { name: 'x', description: 'd' }\nconst s = '\\u{110000}'\n", Some("Code point out of bounds (2:14)")),
    ("octal-literal", "export const meta = { name: 'x', description: 'd' }\nconst n = 010\n", Some("Invalid number (2:10)")),
    ("octal-escape", "export const meta = { name: 'x', description: 'd' }\nconst s = '\\012'\n", Some("Octal literal in strict mode (2:11)")),
    ("with-statement", "export const meta = { name: 'x', description: 'd' }\nwith (Math) { log(PI) }\n", Some("'with' in strict mode (2:0)")),
    ("redeclare-let", "export const meta = { name: 'x', description: 'd' }\nlet x = 1\nlet x = 2\n", Some("Identifier 'x' has already been declared (3:4)")),
    ("redeclare-const-var", "export const meta = { name: 'x', description: 'd' }\nconst y = 1\nvar y = 2\n", Some("Identifier 'y' has already been declared (3:4)")),
    ("const-no-init", "export const meta = { name: 'x', description: 'd' }\nconst z\n", Some("Unexpected token (3:0)")),
    ("await-in-sync-fn", "export const meta = { name: 'x', description: 'd' }\nfunction f() { await agent('p') }\n", Some("Cannot use keyword 'await' outside an async function (2:15)")),
    ("yield-outside-generator", "export const meta = { name: 'x', description: 'd' }\nfunction f() { yield 1 }\n", Some("The keyword 'yield' is reserved (2:15)")),
    ("break-outside-loop", "export const meta = { name: 'x', description: 'd' }\nbreak\n", Some("Unsyntactic break (2:0)")),
    ("continue-outside-loop", "export const meta = { name: 'x', description: 'd' }\nif (1) continue\n", Some("Unsyntactic continue (2:7)")),
    ("assign-rvalue", "export const meta = { name: 'x', description: 'd' }\n1 = 2\n", Some("Assigning to rvalue (2:0)")),
    ("assign-call", "export const meta = { name: 'x', description: 'd' }\nf() = 2\n", Some("Assigning to rvalue (2:0)")),
    ("let-let", "export const meta = { name: 'x', description: 'd' }\nlet let = 1\n", Some("The keyword 'let' is reserved (2:4)")),
    ("reserved-word-binding", "export const meta = { name: 'x', description: 'd' }\nconst class = 1\n", Some("Unexpected keyword 'class' (2:6)")),
    ("new-target-top", "export const meta = { name: 'x', description: 'd' }\nlog(new.target)\n", Some("'new.target' can only be used in functions and class static block (2:4)")),
    ("nested-import", "export const meta = { name: 'x', description: 'd' }\nif (1) { import x from 'y' }\n", Some("'import' and 'export' may only appear at the top level (2:9)")),
    ("duplicate-export", "export const meta = { name: 'x', description: 'd' }\nexport const meta = 2\n", Some("Identifier 'meta' has already been declared (2:13)")),
    ("regex-duplicate-flag", "export const meta = { name: 'x', description: 'd' }\nconst r = /a/gg\n", Some("Duplicate regular expression flag (2:11)")),
    ("regex-bad-flag", "export const meta = { name: 'x', description: 'd' }\nconst r = /a/x\n", Some("Invalid regular expression flag (2:11)")),
    ("regex-bad-group", "export const meta = { name: 'x', description: 'd' }\nconst r = /(a/\n", Some("Invalid regular expression: /(a/: Unterminated group (2:11)")),
    ("python-def", "export const meta = { name: 'x', description: 'd' }\ndef main():\n    return 1\n", Some("Unexpected token (2:4)")),
    ("arrow-newline", "export const meta = { name: 'x', description: 'd' }\nconst f = (a)\n=> a\n", Some("Unexpected token (3:0)")),
    ("optional-chain-template", "export const meta = { name: 'x', description: 'd' }\na?.b`x`\n", Some("Optional chaining cannot appear in the tag of tagged template expressions (2:4)")),
    ("arrow-dup-params", "export const meta = { name: 'x', description: 'd' }\nconst f = (a, a) => 1\n", Some("Argument name clash (2:14)")),
    ("getter-params", "export const meta = { name: 'x', description: 'd' }\nconst o = { get x(a) { return 1 } }\n", Some("getter should have no params (2:17)")),
    ("dup-constructor", "export const meta = { name: 'x', description: 'd' }\nclass A { constructor() {} constructor() {} }\n", Some("Duplicate constructor in the same class (2:27)")),
    ("undeclared-private", "export const meta = { name: 'x', description: 'd' }\nclass A { m() { return this.#x } }\n", Some("Private field '#x' must be declared in an enclosing class (2:28)")),
    ("delete-identifier", "export const meta = { name: 'x', description: 'd' }\nlet q = 1\ndelete q\n", Some("Deleting local variable in strict mode (3:0)")),
    ("emoji-identifier", "export const meta = { name: 'x', description: 'd' }\nconst 😀 = 1\n", Some("Unexpected character '😀' (2:6)")),
    ("hashbang-not-first", "export const meta = { name: 'x', description: 'd' }\n#!/usr/bin/env node\n", Some("Unexpected character '!' (2:1)")),
    ("numeric-separator", "export const meta = { name: 'x', description: 'd' }\nconst n = 1__0\n", Some("Numeric separator must be exactly one underscore (2:12)")),
    ("numeric-separator-trailing", "export const meta = { name: 'x', description: 'd' }\nconst n = 10_\n", Some("Numeric separator is not allowed at the last of digits (2:12)")),
    ("bigint-decimal", "export const meta = { name: 'x', description: 'd' }\nconst n = 1.5n\n", Some("Identifier directly after number (2:13)")),
    ("identifier-after-number", "export const meta = { name: 'x', description: 'd' }\nconst n = 3in[1]\n", Some("Identifier directly after number (2:11)")),
    ("label-redeclare", "export const meta = { name: 'x', description: 'd' }\na: a: for (;;) break a\n", Some("Label 'a' is already declared (2:3)")),
    ("shorthand-init", "export const meta = { name: 'x', description: 'd' }\nconst o = ({ a = 1 })\n", Some("Shorthand property assignments are valid only in destructuring patterns (2:15)")),
    ("optional-chain-assign", "export const meta = { name: 'x', description: 'd' }\na?.b = 1\n", Some("Optional chaining cannot appear in left-hand side (2:0)")),
    ("rest-trailing-comma", "export const meta = { name: 'x', description: 'd' }\nconst [...r,] = []\n", Some("Comma is not permitted after the rest element (2:11)")),
    ("template-bad-escape", "export const meta = { name: 'x', description: 'd' }\nconst s = `\\unicode`\n", Some("Bad escape sequence in untagged template literal (2:11)")),
    ("super-outside-method", "export const meta = { name: 'x', description: 'd' }\nfunction f() { super() }\n", Some("'super' keyword outside a method (2:15)")),
    ("arguments-class-field", "export const meta = { name: 'x', description: 'd' }\nclass A { x = arguments }\n", Some("Cannot use 'arguments' in class field initializer (2:14)")),
    ("html-comment-module", "export const meta = { name: 'x', description: 'd' }\n<!-- comment\n", None),
    ("import-meta-ok-but-await-using", "export const meta = { name: 'x', description: 'd' }\nawait using r = x\n", None),
    ("using-decl", "export const meta = { name: 'x', description: 'd' }\nusing r = x\n", None),
    ("strict-eval-assign", "export const meta = { name: 'x', description: 'd' }\neval = 1\n", Some("Assigning to eval in strict mode (2:0)")),
    ("strict-arguments-binding", "export const meta = { name: 'x', description: 'd' }\nlet arguments = 1\n", Some("Binding arguments in strict mode (2:4)")),
    ("strict-implements", "export const meta = { name: 'x', description: 'd' }\nconst implements = 1\n", Some("The keyword 'implements' is reserved (2:6)")),
    ("legacy-octal-in-template-ok", "export const meta = { name: 'x', description: 'd' }\nconst s = String.raw`\\01`\nreturn s\n", None),
    ("first-line-error", "export const meta = { name: 'x', description: 'd', }}\n", Some("Unexpected token (1:52)")),
    ("meta-ts", "export const meta: Meta = { name: 'x', description: 'd' }\n", Some("Unexpected token (1:17)")),
    ("no-meta-syntax-error", "const x = ;\n", Some("Unexpected token (1:10)")),
    ("empty-script", "", None),
    ("long-line-error", "export const meta = { name: 'x', description: 'd' }\nconst result = await parallel([1, 2, 3].map((i) => () => agent(`task number ${i} with a long prompt`, { label: 'item' + i })))) ;\n", Some("Unexpected token (2:126)")),
    ("long-line-start-error", "export const meta = { name: 'x', description: 'd' }\nconst result = @ await parallel([1, 2, 3].map((i) => () => agent(`task number ${i} with a long prompt that keeps going on`))) ;\n", Some("Unexpected character '@' (2:15)")),
    ("crlf-lines", "export const meta = { name: 'x', description: 'd' }\r\nconst a = 1\r\nconst b: number = 2\r\n", Some("Unexpected token (3:7)")),
    ("tabs-before-error", "export const meta = { name: 'x', description: 'd' }\n\t\tconst b: number = 2\n", Some("Unexpected token (2:9)")),
    ("astral-before-error", "export const meta = { name: 'x', description: 'd' }\nlog('😀😀'); const b: number = 2\n", Some("Unexpected token (2:20)")),
    ("unicode-escape-identifier", "export const meta = { name: 'x', description: 'd' }\nconst \\u0061wait = 1\n", Some("Cannot use keyword 'await' outside an async function (2:6)")),
    ("invalid-unicode-escape-id", "export const meta = { name: 'x', description: 'd' }\nconst \\u00 = 1\n", Some("Bad character escape sequence (2:8)")),
    ("keyword-escape", "export const meta = { name: 'x', description: 'd' }\n\\u0069f (1) {}\n", Some("Escape sequence in keyword if (2:0)")),
    ("trailing-comma-call-ok", "export const meta = { name: 'x', description: 'd' }\nlog(1, 2,)\nreturn 1\n", None),
    ("spread-trailing-param", "export const meta = { name: 'x', description: 'd' }\nfunction f(...a,) {}\n", Some("Comma is not permitted after the rest element (2:15)")),
    ("async-arrow-await-param", "export const meta = { name: 'x', description: 'd' }\nconst f = async (await) => 1\n", Some("Unexpected token (2:22)")),
    ("for-in-init", "export const meta = { name: 'x', description: 'd' }\nfor (let i = 0 in o) {}\n", Some("for-in loop variable declaration may not have an initializer (2:5)")),
    ("for-of-let-async", "export const meta = { name: 'x', description: 'd' }\nfor (async of x) {}\n", Some("Unexpected token (2:14)")),
    ("class-extends-call-ok", "export const meta = { name: 'x', description: 'd' }\nclass A extends (B) {}\nreturn 1\n", None),
    ("object-dup-proto", "export const meta = { name: 'x', description: 'd' }\nconst o = { __proto__: 1, __proto__: 2 }\n", Some("Redefinition of __proto__ property (2:26)")),
    ("lone-surrogate-ok", "export const meta = { name: 'x', description: 'd' }\nconst s = '\\uD800'\nreturn s\n", None),
    ("deep-research-like", "export const meta = { name: 'x', description: 'd' }\nconst results = await pipeline([\n  () => agent('a'),\n  (prev) => agent(`b ${prev}`),\n])\nreturn results\n", None),
    ("valid-complex", "export const meta = { name: 'x', description: 'd' }\nphase('one')\nconst xs = await parallel([1,2].map(i => () => agent(`p${i}`, { label: `l${i}` })))\nfor await (const x of xs) log(x)\nclass K { #p = 1; static { this.q = 2 } get p() { return this.#p } }\nlabel: for (const [a, { b = 2, ...c }] of []) { if (a) continue label; break }\nreturn { xs, n: 1_000n, r: /a(?<n>b)\\k<n>/dgimsuy, t: `${1}` }\n", None),
];

const REPORTS: &[(&str, &str)] = &[
    ("ts-var-annotation", "Script parse error: Unexpected token (2:7)\n\nconst n: number = 1\n       ^\n\nWorkflow scripts must be plain JavaScript — common causes are TypeScript syntax (type annotations, interfaces, generics) and broken string quoting or escaping."),
    ("long-line-error", "Script parse error: Unexpected token (2:126)\n\n> () => agent(`task number ${i} with a long prompt`, { label: 'item' + i })))) ;\n                                                                             ^\n\nWorkflow scripts must be plain JavaScript — common causes are TypeScript syntax (type annotations, interfaces, generics) and broken string quoting or escaping."),
    ("astral-before-error", "Script parse error: Unexpected token (2:20)\n\nlog('😀😀'); const b: number = 2\n                    ^\n\nWorkflow scripts must be plain JavaScript — common causes are TypeScript syntax (type annotations, interfaces, generics) and broken string quoting or escaping."),
    ("tabs-before-error", "Script parse error: Unexpected token (2:9)\n\n\t\tconst b: number = 2\n         ^\n\nWorkflow scripts must be plain JavaScript — common causes are TypeScript syntax (type annotations, interfaces, generics) and broken string quoting or escaping."),
    ("first-line-error", "Script parse error: Unexpected token (1:52)\n\nexport const meta = { name: 'x', description: 'd', }}\n                                                    ^\n\nWorkflow scripts must be plain JavaScript — common causes are TypeScript syntax (type annotations, interfaces, generics) and broken string quoting or escaping."),
    ("unterminated-string", "Script parse error: Unterminated string constant (2:10)\n\nconst s = 'abc\n          ^\n\nWorkflow scripts must be plain JavaScript — common causes are TypeScript syntax (type annotations, interfaces, generics) and broken string quoting or escaping."),
];

const ADVICE: &str = "Workflow scripts must be plain JavaScript \u{2014} common causes are TypeScript syntax (type annotations, interfaces, generics) and broken string quoting or escaping.";

#[test]
fn corpus_matches_reference_messages() {
    let mut mismatches = Vec::new();
    for (name, source, expected) in CORPUS {
        let got = check(source).err().map(|error| error.message);
        if got.as_deref() != *expected {
            mismatches.push(format!("{name}: expected {expected:?}, got {got:?}"));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn reports_match_reference_layout() {
    for (name, expected) in REPORTS {
        let source = CORPUS.iter().find(|(n, ..)| n == name).expect("corpus entry").1;
        let error = check(source).expect_err(name);
        assert_eq!(report(source, &error), *expected, "{name}");
    }
}

#[test]
fn report_splits_lines_on_newline_only() {
    let empty = format!("Script parse error: Unexpected token (3:7)\n\n\n^\n\n{ADVICE}");
    let source = "export const meta = { name: 'x', description: 'd' }\nlog(1)\u{2028}const b: number = 2\n";
    assert_eq!(report(source, &check(source).unwrap_err()), empty);
    let source = "export const meta = { name: 'x', description: 'd' }\rconst b: number = 2\n";
    let error = check(source).unwrap_err();
    assert_eq!(error.message, "Unexpected token (2:7)");
    assert_eq!(report(source, &error), format!("Script parse error: Unexpected token (2:7)\n\n\n^\n\n{ADVICE}"));
}

/// An array `depth` deep in `functions` declared one inside another.
fn in_functions(functions: usize, depth: usize) -> String {
    let open: String = (0..functions).map(|at| format!("function f{at}(){{")).collect();
    format!("{open}{}1{}{}", "[".repeat(depth), "]".repeat(depth), "}".repeat(functions))
}

/// The deepest script of each construct 2.1.346 reads, measured with paired
/// `Workflow` calls after the same `meta` line; one level more is refused.
const DEEPEST: &[(&str, usize, fn(usize) -> String)] = &[
    ("parentheses", 8909, |d| format!("return {}1{}", "(".repeat(d), ")".repeat(d))),
    ("brackets", 11651, |d| format!("return {}1{}", "[".repeat(d), "]".repeat(d))),
    ("brackets, thrown", 11651, |d| format!("throw {}1{}", "[".repeat(d), "]".repeat(d))),
    ("brackets after a sequence", 11651, |d| format!("return 1,{}1{}", "[".repeat(d), "]".repeat(d))),
    ("brackets, a statement", 11650, |d| format!("{}1{};", "[".repeat(d), "]".repeat(d))),
    ("brackets, no semicolon", 11650, |d| format!("{}1{}", "[".repeat(d), "]".repeat(d))),
    ("brackets, assigned to", 11650, |d| format!("{}a{} = 1", "[".repeat(d), "]".repeat(d))),
    ("brackets, a declaration", 11650, |d| format!("let x = {}1{};", "[".repeat(d), "]".repeat(d))),
    ("brackets, an assignment", 11650, |d| format!("let x; x = {}1{};", "[".repeat(d), "]".repeat(d))),
    ("brackets, voided", 11650, |d| format!("void {}1{};", "[".repeat(d), "]".repeat(d))),
    ("brackets, voided 20 times", 11647, |d| format!("{}{}1{};", "void ".repeat(20), "[".repeat(d), "]".repeat(d))),
    ("brackets, returned voided", 11650, |d| format!("return void {}1{}", "[".repeat(d), "]".repeat(d))),
    ("brackets, returned voided 20 times", 11647, |d| format!("return {}{}1{}", "void ".repeat(20), "[".repeat(d), "]".repeat(d))),
    ("brackets after a comma", 11650, |d| format!("1, {}1{};", "[".repeat(d), "]".repeat(d))),
    ("brackets under if", 11650, |d| format!("if(1){}1{}", "[".repeat(d), "]".repeat(d))),
    ("brackets returned under if", 11650, |d| format!("if(1)return {}1{}", "[".repeat(d), "]".repeat(d))),
    ("brackets under a label", 11650, |d| format!("x:{}1{}", "[".repeat(d), "]".repeat(d))),
    ("brackets in a block", 11650, |d| format!("{{{}1{}}}", "[".repeat(d), "]".repeat(d))),
    ("brackets in 20 blocks", 11647, |d| format!("{}{}1{}{}", "{".repeat(20), "[".repeat(d), "]".repeat(d), "}".repeat(20))),
    ("brackets in a function", 11650, |d| format!("function g(){{{}1{}}}", "[".repeat(d), "]".repeat(d))),
    ("brackets returned in a function", 11650, |d| format!("function g(){{return {}1{}}}", "[".repeat(d), "]".repeat(d))),
    ("brackets in two functions", 11649, |d| format!("function g(){{function h(){{{}1{}}}}}", "[".repeat(d), "]".repeat(d))),
    ("brackets in 5 functions", 11647, |d| in_functions(5, d)),
    ("brackets in 10 functions", 11644, |d| in_functions(10, d)),
    ("brackets in 20 functions", 11637, |d| in_functions(20, d)),
    ("brackets in 40 functions", 11623, |d| in_functions(40, d)),
    ("brackets in 80 functions", 11595, |d| in_functions(80, d)),
    ("parentheses, a statement", 8909, |d| format!("{}1{};", "(".repeat(d), ")".repeat(d))),
    ("calls, a statement", 7971, |d| format!("{}1{};", "f(".repeat(d), ")".repeat(d))),
    ("news, a statement", 100974, |d| format!("{}X;", "new ".repeat(d))),
    ("arrows, a statement", 8655, |d| format!("{}1;", "() => ".repeat(d))),
    ("bare arrows, a statement", 11219, |d| format!("{}1;", "a=>".repeat(d))),
    ("imports, a statement", 14425, |d| format!("{}1{};", "import(".repeat(d), ")".repeat(d))),
    ("computed members, a statement", 9771, |d| format!("{}1{};", "a[".repeat(d), "]".repeat(d))),
    ("prefix operators, a statement", 60585, |d| format!("{}1;", "!".repeat(d))),
    ("capturing groups", 16829, |d| format!("return /{}a{}/", "(".repeat(d), ")".repeat(d))),
    ("named groups", 16829, |d| format!("return /{}a{}/", "(?<n>".repeat(1) + &"(".repeat(d - 1), ")".repeat(d))),
    ("capturing groups, u", 16829, |d| format!("return /{}a{}/u", "(".repeat(d), ")".repeat(d))),
    ("(?: groups", 23302, |d| format!("return /{}a{}/", "(?:".repeat(d), ")".repeat(d))),
    ("lookaheads", 23302, |d| format!("return /{}a{}/", "(?=".repeat(d), ")".repeat(d))),
    ("lookbehinds", 23302, |d| format!("return /{}a{}/", "(?<!".repeat(d), ")".repeat(d))),
    ("(?: groups, a statement", 23301, |d| format!("/{}a{}/;", "(?:".repeat(d), ")".repeat(d))),
    ("v classes", 17820, |d| format!("return /{}a{}/v", "[".repeat(d), "]".repeat(d))),
    ("v classes, a statement", 17819, |d| format!("/{}a{}/v;", "[".repeat(d), "]".repeat(d))),
    ("prefix operators", 60585, |d| format!("return {}1", "!".repeat(d))),
    ("typeof", 60585, |d| format!("return {}1", "typeof ".repeat(d))),
    ("exponents", 43275, |d| format!("return 1{}", "**1".repeat(d))),
    ("awaits", 43275, |d| format!("return {}1", "await ".repeat(d))),
    ("news", 100974, |d| format!("return {}X", "new ".repeat(d))),
    ("array patterns", 33660, |d| format!("let {}a{} = 1", "[".repeat(d), "]".repeat(d))),
    ("object patterns", 33660, |d| format!("let {}a{} = 1", "{a:".repeat(d), "}".repeat(d))),
    ("class extends", 21637, |d| format!("return {}X{}", "class extends ".repeat(d), "{}".repeat(d))),
    ("blocks", 75739, |d| format!("{}{}", "{".repeat(d), "}".repeat(d))),
    ("arrows", 8655, |d| format!("return {}1", "() => ".repeat(d))),
    ("bare arrows", 11219, |d| format!("return {}1", "a=>".repeat(d))),
    ("function defaults", 11651, |d| format!("return {}1{}", "function(a=".repeat(d), "){}".repeat(d))),
    ("imports", 14425, |d| format!("return {}1{}", "import(".repeat(d), ")".repeat(d))),
    ("if chains", 100_975, |d| format!("{}1", "if(1)".repeat(d))),
    ("object literals", 10445, |d| format!("return {}1{}", "{a:".repeat(d), "}".repeat(d))),
    ("calls", 7971, |d| format!("return {}1{}", "f(".repeat(d), ")".repeat(d))),
    ("templates", 9771, |d| format!("return {}1{}", "`${".repeat(d), "}`".repeat(d))),
    ("computed members", 9771, |d| format!("return {}1{}", "a[".repeat(d), "]".repeat(d))),
    ("conditionals", 43275, |d| format!("return {}1", "1?1:".repeat(d))),
    ("assignments", 60584, |d| format!("let a; a{}", "=a".repeat(d))),
];

const META: &str = "export const meta = {name:'x',description:'d'};\n";

#[test]
fn nesting_is_refused_one_level_past_what_the_reference_reads() {
    let refusal = "The script nests too deeply to be read. Split its longest expression into several statements.";
    let mut wrong = Vec::new();
    for &(name, deepest, script) in DEEPEST {
        let read = format!("{META}{}", script(deepest));
        if check(&read).is_err() {
            wrong.push(format!("{name}: {deepest} deep is refused"));
        }
        let refused = format!("{META}{}", script(deepest + 1));
        match check(&refused) {
            Err(error) if report(&refused, &error) == refusal => {}
            other => wrong.push(format!("{name}: {} deep gives {other:?}", deepest + 1)),
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn operator_runs_and_yields_read_to_the_input_cap() {
    // 2.1.346 reads these as long as the 512 KiB script cap allows.
    for script in [format!("return 1{}", "+1".repeat(200_000)), format!("function*g(){{return {}1}}", "yield ".repeat(87_000))] {
        assert_eq!(check(&format!("{META}{script}")), Ok(()));
    }
}

#[test]
fn the_launch_wrapper_reads_a_body_as_deep_as_the_check_does() {
    for &(name, deepest, script) in DEEPEST {
        let body = script(deepest);
        assert!(instrument(&body).is_ok(), "{name} {deepest} deep");
    }
}

#[test]
#[ignore]
fn differential_against_reference() {
    let path = crate::runtime_env::var("WFPARSE_DIFF").expect("WFPARSE_DIFF");
    let cases: Vec<serde_json::Value> = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let mut mismatches = Vec::new();
    for case in &cases {
        let source = case["source"].as_str().unwrap();
        let expected = case["message"].as_str();
        let got = check(source).err().map(|error| error.message);
        if got.as_deref() != expected {
            mismatches.push(format!("{}: expected {expected:?}, got {got:?}", case["name"].as_str().unwrap_or("?")));
        }
    }
    assert!(mismatches.is_empty(), "{} of {} differ:\n{}", mismatches.len(), cases.len(), mismatches.join("\n"));
}

#[test]
fn script_body_matches_reference() {
    let source = "// c\nexport const meta = {\n  name: 'x',\n  description: 'd',\n};\n\n;\n   const a = 1\nthrow new Error('ml')";
    assert_eq!(script_body(source).as_deref(), Some("const a = 1\nthrow new Error('ml')"));
    assert_eq!(script_body("const x = ;"), None);
}

#[test]
fn instrument_matches_reference_transform() {
    let body = "const v = await f(await g); const h = async (x) => x.y\nasync function* gen(){ yield 1; yield* o; return 2 }\nfor await (const q of src) {}\nreturn await v";
    let expected = "const v = await  __wRg$((f(await  __wRg$((g))))); const h = async (x) =>  __wRg$((x.y))\nasync function* gen(){ yield  __wRg$((1)); yield*  __wRg$a((o)); return  await __wRg$((2)) }\nfor await (const q of  __wRg$a((src))) {}\nreturn  __wRg$((await  __wRg$((v))))";
    let instrumented = instrument(body).unwrap_or_else(|error| panic!("{error}")).script;
    assert_eq!(instrumented.body, expected);
    assert_eq!(instrumented.functions.len(), 2);
    assert!(instrumented.functions.iter().all(|(range, _)| range[0] >= 2 && range[2] <= 3));
    assert!(instrumented.lowered.is_empty());
    let plain = "const a = 1\nthrow new Error('ml')";
    assert_eq!(instrument(plain).map(|launch| launch.script.body).as_deref(), Ok(plain));
}

#[test]
fn instrument_refuses_like_reference() {
    for (body, message) in [
        ("const __wRg$x = 1", "Identifier '__wRg$x' is reserved."),
        ("await import('m')", "import() is not available in workflow scripts."),
        ("await using r = z", "'await using' declarations are not supported in workflow scripts."),
    ] {
        assert_eq!(instrument(body).ok().and_then(|launch| launch.refusal).as_deref(), Some(message), "{body}");
    }
    assert_eq!(instrument("const u = import.meta.url").err().as_deref(), Some("Cannot use 'import.meta' outside a module (2:10)"));
    let case = instrument("switch (1) { case 1: using a = null }").ok().and_then(|launch| launch.compile_error);
    assert_eq!(case.as_deref(), Some("'using' declaration is not allowed directly in a switch case or default clause."));
}

#[test]
fn using_is_lowered_with_mapped_frames() {
    let body = "{ using a = make(), b = other; work() }\nfor (using x of xs) step(x)";
    let launch = instrument(body).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(launch.refusal, None);
    assert_eq!(launch.script.body, "{const __wRg$u0 = __wRg$ue(); try { const a = __wRg$ua(__wRg$u0, (make())), b = __wRg$ua(__wRg$u0, (other)); work() } catch (__wRg$x) { __wRg$uc(__wRg$u0, __wRg$x) } finally { __wRg$ud(__wRg$u0) }}\nfor (const x of xs) { const __wRg$u1 = __wRg$ue(); try { __wRg$ua(__wRg$u1, x);step(x)} catch (__wRg$x) { __wRg$uc(__wRg$u1, __wRg$x) } finally { __wRg$ud(__wRg$u1) } }");
    let first = launch.script.lowered[1];
    assert_eq!((first[0], first[3], first[4]), (2, 2, 9));
    let close = launch.script.lowered.iter().find(|span| span[3] == 4).expect("block close");
    assert_eq!((close[0], close[4]), (2, 2));
}
