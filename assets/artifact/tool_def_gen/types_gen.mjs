// Generates `assets/artifact/types_listing.js` from the 2.1.337 bundle: the
// Artifact tool's type actions — `list_types`, `describe_type`, `quickstart`
// and the create from a type (`type_url` on a publish) — as the tool's own
// `call` branches (chunk 3199, `MKl` in chunk 3195) run them, with every
// definition they reach, and the result texts its
// `mapToolResultToToolResultBlockParam` writes for them.
//
// The branches are copied from the tool's `call` and text mapper (`SNIPPET`
// below) and resolved in the tool chunk's scope like any other definition.
// The host (`src/tools/artifact_types.rs`) supplies what the bundle's runtime
// would: frame API answers (`__Lg`), sleeps, the rollout and environment
// readers, the permission rules, artifact file reads and the session facts.
import { build, emitMethodFn, PARENT } from "./gen.mjs";
import { load, resolve, freeIds } from "./walk.mjs";
import fs from "fs";

const babel = await import(process.env.PRETTIER_BABEL);

const STOPS = {
  "508:m": "() => __hostCall(\"uuid\")",
  // Session state: one `w()` record per process, as `de()` keeps it.
  "508:de": "() => __state",
  // The session record the per-host caches key on.
  "39:N": "() => __session",
  // No per-request async context runs in this runtime, so `pM` only marks
  // the session as having read others' writing.
  "205:aDt": "() => void 0",
  "2642:pM": "() => { __state.readOthersWriting = !0; }",
  // `sha256Hex` over text.
  "109:Ke": "(e) => __hostCall(\"sha256\", { text: String(e) })",
  // This build sends every frame request directly: no cloud-session relay,
  // no agent-scoped artifacts.
  "607:V0e": "() => false",
  "607:OB": "() => false",
  "607:bHe": "() => false",
  "607:Zar": "() => \"direct\"",
  // A local launch: not diskless, no cloud-session surface, and no
  // remote-control bridge session.
  "39:Ee": "() => false",
  "39:vJ": "() => void 0",
  "902:Var": "() => void 0",
  "57:f": "__lazy",
  // Analytics events.
  "117:l": "() => {}",
  "117:Hl": "async () => {}",
  // Who is publishing, as the clone's publish reads it.
  "1290:cot": "() => __in.publishContext",
  "1303:DG": "(ctx, target, url, behavior, o) => __host.ruleFor({ action: o.action, url, ...o.fields }, behavior, o.wholeToolAskAnswered === true)",
  // The wrapped tool the write checks pass along (`V0`): only its name and
  // path reach the policy.
  "3199:V0": "{ name: \"Artifact\", getPath: (e) => __ra_getPath(e) }",
  // The tool itself, which the branches pass only to the rule checks above.
  "3199:pi": "{ tool: { name: \"Artifact\", getPath: (e) => __ra_getPath(e) } }",
  // `Oer`: the downloaded-from-the-internet mark a saved file gets under the
  // `tengu_cozy_balloon` rollout (off unless the payload turns it on); this
  // build writes no such mark.
  "626:Oer": "async () => {}",
  // `Nre`: persisting the app state's artifact links, which this build's
  // app state does not hold.
  "1444:Nre": "() => {}",
  // `Via`: a deleted artifact's live watch ends with it (the launch flag
  // this build does not keep).
  "1323:Via": "(slug) => void __hostCall(\"liveDeleted\", { slug })",
  // The input schema this session sends (`b4()`): its fields and actions.
  "1534:b4": "() => __in.schema",
  // The account's pins-by-organization preference a pin also writes; the
  // clone's pin action leaves it as well.
  "1527:C": "async () => {}",
  // With no live subscription there is never an arming transcript to fill.
  "3199:to": "() => {}",
  // The start kit's saved-files lines; with the kit off nothing is saved.
  "3199:Mm": "null",
  // The REPL route notes need the Artifact REPL tool, which this build does
  // not offer.
  "1523:RSi": "() => \"\"",
  "1523:t4a": "() => null",
  // Rollouts, environment, frozen gates.
  "279:S": "__flag",
  "294:K": "(name, o) => __host.safeFlag(name, o.safe)",
  "80:r": "__env",
  "80:Xr": "__env",
  "1534:q": "() => __in.gates",
  "1292:pS": "() => __in.toolset === true",
  "1534:me": "() => __in.publishEdits === true",
  // The Artifact switch is on in a session running the tool's call.
  "720:v9": "() => true",
  "78:wn": "() => ({ CLAUDE_AI_ORIGIN: \"https://claude.ai\" })",
  // Telemetry and debug logging.
  "49:t": "() => {}",
  "118:a": "() => {}",
  "118:m": "() => {}",
  "118:c": "() => {}",
  "51:i": "() => {}",
  "49:_": "(e, n, r) => JSON.stringify(e, n, r)",
  "608:cv": "(e) => `Not authenticated \\u2014 run /login (${e})`",
  // The frame API client and its waits: the host sends each request.
  "607:Lg": "__Lg",
  "1522:Pe": "async () => {}",
  // `Xt` and `xr` for resume_replies (`Zia`): a paused artifact's pause lifts
  // where its watch runs (`src/tools/artifact_watch.rs`, whose auto-reply
  // latches `artifactTypesRun` mirrors into `de().wakes`), and the watch's
  // task is the one the resume answers with.
  "1323:Xt": "(reg, slug) => __hostCall(\"liveLiftPause\", { slug })",
  "1323:xr": "(reg, slug) => __hostCall(\"liveAutoReactTask\", { slug }) ?? void 0",
  // `PO`: comments are available (`Jed(dte)` registers the comments gate,
  // chunk 1534, at load).
  "1313:PO": "() => __in.gates?.commentsOn === !0",
  "1323:ct": "(slug, o) => void __hostCall(\"monitorArm\", { slug, title: o?.title ?? null })",
  "1323:wBr": "() => {}",
  // The comment monitors' transcript record (chunk 1314) is the host's
  // (`src/tools/artifact_monitor.rs`): `S8l` reads an entry, `IHn` stops
  // one, `zen` forgets some; `WSe` only binds the record to the session.
  "1314:S8l": "(slug) => __hostCall(\"monitorState\", { slug }) ?? void 0",
  "1314:IHn": "(slug) => void __hostCall(\"monitorStop\", { slug })",
  "1314:zen": "(e) => void __hostCall(\"monitorForget\", { slugs: typeof e === \"string\" ? [e] : [...e] })",
  "1314:WSe": "() => {}",
  // The live watches the session holds (`src/tools/artifact_watch.rs`):
  // `zia` stops one, `_ct` lists the running ones, `saa` the ones arming,
  // backing off or ended, `raa` a row whose handshake has not finished.
  "1323:zia": "(slug) => __hostCall(\"liveUnwatch\", { slug })",
  "3175:qUr": "async () => ({ wasWatching: !1, teardown: void 0 })",
  "3175:y3s": "async () => ({ outcome: \"skipped\", reason: \"remote\" })",
  "3175:KUr": "() => []",
  "1323:_ct": "(ctx, slug) => __hostCall(\"liveRows\", { slug: slug ?? null })",
  "1323:raa": "(e) => e.connecting === !0",
  "1323:I3s": "() => []",
  "1323:saa": "(ctx, slug) => __hostCall(\"liveArms\", { slug: slug ?? null })",
  "1323:X9l": "() => []",
  "1290:lot": "() => __hostCall(\"liveOn\")",
  "1323:ge": "__liveSubscribe",
  // `Mr`: an asked-for watch; its reply wiring is the host's
  // (`src/tools/artifact_autoreact.rs`), which the watch carries once open.
  "1323:Mr": "() => ({ seedKnownVerFromBoot: !0, explicit: !0, pickUpRecentSummons: !0 })",
  // `Gen`: the auto-reply opt-in (`tengu_sorrel_trellis`, default on).
  "1320:Gen": "() => __hostCall(\"autoReactOn\")",
  // The auto-reply composer's reads (`artifactAutoReply` below): no ledger
  // carries scan state across a resume (`Lo`), the session's main model
  // composes (`gt`), and its output ceiling is the host's (`ppr`).
  "1320:Lo": "() => null",
  "279:gt": "() => __in.model",
  "279:ppr": "(m) => __hostCall(\"modelOutputCap\", { model: m ?? null })",
  // `DAe`: a model that cannot run with thinking off keeps a 2048-token
  // thinking floor; the model table is the host's.
  "279:DAe": "(m) => (__hostCall(\"keepsThinking\", { model: m ?? null }) ? [void 0, 2048] : [!1, 0])",
  // `zme`: whether a request to the model may carry cache breakpoints.
  "1021:zme": "(m) => __hostCall(\"promptCaching\", { model: m ?? null })",
  // `dse`: whether a query source's cache breakpoints may hold for an hour.
  "1021:dse": "(q) => __hostCall(\"cacheHour\", { querySource: q })",
  "crypto:randomBytes": "(n) => Buffer.from(__hostCall(\"randomBytes\", { n }), \"base64\")",
  "123:sy": "__pinWriteTarget",
  "3179:zsa": "() => {}",
  "1522:ce": "() => __hostCall(\"bearerFingerprint\")",
  "279:Yd": "async () => !1",
  "util:promisify": "__promisify",
  "3181:NUr": "() => void 0",
  "871:hQ": "() => null",
  "39:To": "(e) => e.of(__session.host)",
  "39:C": "__session",
  "fs:*": "__fs",
  "fs/promises:*": "__fsp",
  "49:ua": "(e) => __hostCall(\"spellings\", { path: e, mode: \"permission\" }).spellings",
  "49:Cg": "(fs, e) => __hostCall(\"resolveReal\", { path: e }).real",
  "600:fT": "() => __hostCall(\"scratchpadDir\")",
  "600:sL": "() => __hostCall(\"scratchpadDir\") !== null",
  "600:BY": "async () => __hostCall(\"scratchpadDir\")",
  "39:_o": "() => __in.originalCwd",
  "39:we": "() => __in.originalCwd",
  "39:n": "() => __session",
  "600:p1": "(tool, input, ctx, h) => typeof tool?.getPath !== \"function\" ? { behavior: \"ask\", message: `Claude requested permissions to use ${tool?.name}, but you haven't granted it yet.` } : __hostCall(\"editPermission\", { path: h?.requested ?? tool.getPath(input), spellings: h?.spellings ?? null })",
  "600:rP": "(tool, input, ctx, h) => typeof tool?.getPath !== \"function\" ? { behavior: \"ask\", message: `Claude requested permissions to use ${tool?.name}, but you haven't granted it yet.` } : __hostCall(\"readPermission\", { path: tool.getPath(input), spellings: h?.spellings ?? null })",
  "600:SV": "(e) => __hostCall(\"readPermission\", { path: e, spellings: null })",
  "593:Xo": "(ctx, tool) => __hostCall(\"toolRule\", { tool: tool?.name ?? null, behavior: \"deny\" })",
  "593:Hi": "(ctx, tool) => __hostCall(\"toolRule\", { tool: tool?.name ?? null, behavior: \"ask\" })",
  "600:Yg": "{ name: \"Read\" }",
  "3181:Rn": "(read, t, o, s, pin) => ({ read, pin })",
  "1525:WTe": "(e) => { const r = __hostCall(\"resolveReal\", { path: e }); return r.kind === \"unresolved\" ? { kind: \"unresolved\", error: Object.assign(new Error(r.message), { code: r.code }) } : r; }",
  "600:bjn": "() => !1",
  "600:fge": "(e, o) => __hostCall(\"writeSafety\", { path: e, spellings: o ?? [e] })",
  "600:Ja": "(e, ctx, kind, behavior) => __hostCall(\"pathRule\", { path: e, kind, behavior })",
  "600:dfn": "(e, ctx, kind) => __hostCall(\"pathAllowRule\", { paths: e, kind })",
  "49:Ae": "(e, n) => __hostCall(\"spellings\", { path: e, mode: n })",
  "1293:HB": "(e) => __hostCall(\"networkPath\", { path: e })",
  "31:q3": "(e) => __hostCall(\"networkPath\", { path: e })",
  "120:Ys": "() => __in.cwd",
  "120:ue": "() => __in.cwd",
  "53:E": "() => __hostCall(\"platform\")",
  "os:*": "__os",
  "path:*": "__path",
  "39:W": "() => __in.sessionId",
  "720:G": "() => null",
  "199:Ae": "() => \"firstParty\"",
  "185:pm": "() => null",
  "crypto:createHash": "__createHash",
  "crypto:randomUUID": "() => __hostCall(\"uuid\")",
  "crypto:randomInt": "(a, b) => b === void 0 ? Math.floor(Math.random() * a) : a + Math.floor(Math.random() * (b - a))",
  "1319:r": "(a, b) => a + Math.floor(Math.random() * (b - a))",
  "1021:sT": "() => []",
  "368:Tu": "() => __hostCall(\"managedRulesOnly\") === !0",
  "1320:laa": "() => !1",
  "279:lb": "async () => __hostCall(\"credentialSource\")",
  "608:Ehs": "() => ({ info: __hostCall(\"account\") ?? void 0, storeBearerOnly: !1 })",
  // `AGn`: the signed-in account the roster is cached under.
  "608:AGn": "() => __hostCall(\"account\") ?? void 0",
  "607:xms": "() => __hostCall(\"bearerFingerprint\")",
  "607:l7a": "async () => {}",
  // `Hms`: the cloud session's relay hop; a local session sends directly.
  "607:Hms": "async () => { throw new Error(\"relay unavailable\"); }",
  "443:tn": "__tn",
  // `Lgt`: the roster an asset call fetched is the session's; the clone
  // caches the account's roster itself (`artifact::refresh_roster`).
  "1290:Lgt": "(e) => { if (e.session !== __state) return { adopted: !1, persisted: Promise.resolve() }; e.session.roster = e.roster; if (e.roster.capabilities.includes(\"assets\")) e.session.assetsOnRoster = !0; return { adopted: !0, persisted: Promise.resolve() }; }",
  "1320:Vjo": "() => null",
  "279:lR": "(e, o) => e === \"plan\" && o === !0",
  "245:Pc": "__Pc",
  "924:Pg": "() => ({})",
  "1523:G": "__sleep",
  "228:Rr": "(n) => ({ signal: n ?? __never.signal, cleanup: () => {} })",
  "159:ao": "() => new AbortController()",
  // The control-tag hiding the clone already owns (`a$`).
  "1293:tZ": "(e, o = \"all\") => __host.hide(e, o)",
  // Artifact file reads through the clone's read path.
  "1293:Bie": "(e) => __host.readFile(e, e.file)",
  "1293:ipn": "(e, path) => __host.readFile(e, path)",
  // Permission rules: the session's policy decides which rule governs a call.
  "3195:BBo": "(e, s, rules, n) => __host.ruled(rules, n === true)",
  "1303:mM": "(ctx, target, url, behavior) => __host.ruleFor({ url }, behavior, false)",
  "402:Y": "(ctx) => ctx",
  "1303:LY": "(ctx, input, behavior) => __host.ruleFor(input, behavior)",
  "1303:Lor": "(ctx, tool, input, behavior) => __host.ruleFor(input, behavior)",
  // `P`: whether reading another artifact's files or store needs no ask.
  "3193:P": "(target, owned, kind) => __hostCall(\"readConsent\", { slug: target.slug, owned, kind })",
  // Whether the default design system can be read here (`Ena`): the share
  // probe, the rules and the read consent are the clone's.
  "3193:Ena": "async (url, signal, ctx, store, ran) => __hostCall(\"designSystemGate\", { url, store, pipelineRan: ran === true })",
  // `BTe`: the design system's file list, for its token cards, and `X`: a
  // read of its store. This build serves neither (no `list_files`, no
  // `read_db`), so the README comes from its published files.
  "3193:BTe": "async () => null",
  "3193:X": "async () => ({ kind: \"error\", code: \"not_declared\" })",
  // The `artifact-design` guidance the clone builds (`WBo`, `$Kl`).
  "1550:WBo": "(model, id) => __host.designBody(model, id)",
  "1550:$Kl": "(id) => __host.rememberedDesignBody(id)",
  // Org policy limits.
  "333:On": "(key) => __host.policyAllowed(key)",
  // No first-party Claude Docs connector is attached in this build.
  "3194:FOn": "() => false",
  "412:$c": "() => []",
  // The ask-first section needs a desktop or claude.ai host.
  "712:vds": "() => false",
  // The quickstart start kit needs a tool this build does not offer.
  "3195:k": "{ startKitOn: () => false, renderQuickstartStartKit: () => null, findDesignSystemFile: () => undefined, capabilitiesSkillInPool: () => false, replToolInPool: () => false, startKitKind: () => undefined }",
  "3195:Pe": "() => false",
  // `eh`/`Qf`: the created Artifact's watch arms in the background and the
  // result names the state it starts from; nothing fills an arming
  // transcript here. The publish's title names its comment monitor.
  "3199:eh": "(Z, n) => ({ liveSubscription: __hostCall(\"livePublish\", { slug: Z.slug, url: Z.url, version: Z.version ?? null, title: n.title ?? null, publishContext: n.publishContext }), armingTranscript: void 0 })",
  // The new Artifact's browser surface and app-state link are the host's.
  "3199:xg": "(n, Z, title) => __host.created(Z, title)",
  "3199:lh": "(n, Z) => __host.opened(Z, \"at_create\")",
  "3179:Gsa": "(Z) => __host.opened(Z, \"after_first_write\")",
  // The cloud session's artifact mount: a local session never reads
  // through it (`relay` is off).
  "1293:qwo": "async () => ({ ok: !1, reason: \"relay-unavailable\" })",
};

// The tool's `call` branches and text mapper, in the tool chunk's scope.
const SNIPPET = `
async function __listTypes(e, n) {
  if (de().frozenArtifactTypes?.typeCatalogOn !== !0)
    return (a("artifact_type_list", "catalog_off", { local: !0 }), { data: { artifact_types: [], unavailable: !0 } });
  let T = typeof e.type_query === "string" && e.type_query.trim() !== "" ? e.type_query.trim() : void 0,
    L = await d0e({ ...(T !== void 0 && { query: T }), signal: n.abortController.signal, credentials: n.credentials });
  if (L.err !== null) throw new Tt(L.err, \`list_types_\${L.reason}\`);
  return {
    data: {
      artifact_types: L.rows.map((j) => ({
        title: j.title,
        type_url: j.typeUrl,
        ...(j.description !== void 0 && { description: j.description }),
        ...(j.tier !== void 0 && { tier: j.tier }),
        ...(j.thirdParty && { third_party: !0 }),
      })),
      ...(T !== void 0 && { query: T }),
      ...(L.more && { more: !0 }),
      ...(L.dropped > 0 && { dropped: L.dropped }),
      ...(L.unavailable && { unavailable: !0 }),
      ...(L.rows.some(nzr) && !FOn($c(n)) && { docs_unfillable: !0 }),
    },
  };
}
async function __describeType(e, n) {
  if (de().frozenArtifactTypes?.typeCatalogOn !== !0) throw new Tt(kSi, "describe_type_unavailable");
  let T = Sde(g$(e)),
    { slug: L } = T,
    j = await n2e(L, { signal: n.abortController.signal, credentials: n.credentials });
  if (j.err !== null) throw new Tt(j.err, \`describe_type_\${j.reason}\`);
  let { detail: Z } = j,
    we = Z.firstParty && Z.shipsInstructions ? await orr(T, n.abortController.signal, n.credentials, Z.files, !0) : null;
  if (!Z.firstParty) pM();
  return { data: { artifact_type: ui(Z, we) } };
}
async function __createFromType(e, n, o, confirmed) {
  let { file_path: ce, url: ne } = e,
    U = lko(e),
    V = g$(e),
    le = V !== void 0 ? Co(V) : null,
    Le = de().frozenArtifactTypes,
    P = [],
    y = { account: de().accountEpoch, conversation: de().conversationEpoch },
    Ee = confirmed;
  if (Le?.typeCreateOn !== !0) throw new Tt(ids, "type_url_unavailable");
  if (le === null) throw new Tt("\`type_url\` must be an Artifact URL", "type_url_bad");
  if (ne !== void 0 || U !== void 0 || e.contract !== void 0 || e.deadline !== void 0 || ("force" in e && e.force === !0))
    throw new Tt(
      "a publish with \`type_url\` always creates a new Artifact whose page and settings come from the type \\u2014 remove \`url\`, \`capabilities\`, \`contract\`, \`deadline\`, and \`force\`",
      "type_url_stray_fields",
    );
  if (Um() !== null)
    throw new Tt("creating an Artifact from an Artifact type is not available in eval stub mode", "type_url_stub_mode");
  if (ce !== void 0 && f3s(e) === "after_first_write")
    throw new Tt('\`auto_open\`: "after_first_write" has nothing to wait for with \`file_path\` \\u2014 remove it', "auto_open_with_files");
  if (e.files !== void 0 || e.root !== void 0)
    throw new Tt(
      "\`files\` needs \`file_path\` \\u2014 name one data file as \`file_path\` and the rest in \`files\`",
      "type_url_files_need_file_path",
    );
  let L = await df(le.slug, n);
  if (!L.ok) throw new Tt(L.err, "type_host_grant");
  zg(n);
  let j = Reflect.get(e, bun) === !0,
    Z = await Nf(le.slug, e.title, o?.requestId, n, P, y, Ee).catch((Yt) => {
      if (j) Kg(Yt);
      throw Yt;
    });
  if (j) qg(Z, y);
  xg(n, Z, e.title);
  let { publishContext: we } = fke(n),
    _e = f3s(e);
  if (_e === "after_first_write" && !rh(Z)) Gsa(Z, n, y);
  else lh(n, Z, zLn + Z.slug);
  let Fe = ["label", "description"].filter((Yt) => e[Yt] !== void 0),
    Ye =
      Fe.length > 0
        ? [
            \`\${Fe.map((Yt) => \`\\\`\${Yt}\\\`\`).join(", ")} ignored on create \\u2014 a create takes only the type and an optional title (the description starts as the type's); pass them when you publish files to it.\`,
          ]
        : void 0,
    [ct, Ge, et] = await Promise.all([
      Hf(Z, n, !0),
      Ef(e, Z.slug, n),
      c8a({ slug: Z.slug, signal: n.abortController.signal, credentials: n.credentials }),
    ]);
  if (!et.ok) {
    let { markerLine: Yt, rest: qs } = J6(et.err);
    (Ye ??= []).push(\`\${Yt}created, but files cannot be published to it from this session: \${qs}\`);
  }
  if (de().frozenArtifactTypes?.quickstartOn === !0 && e.design_systems !== void 0)
    (Ye ??= []).push(
      ct.design_systems !== void 0
        ? '\`design_systems\` is an input of action "quickstart" and is ignored on create: the design systems are listed below regardless; if the user declined one or named another, the note above any attached README already says to set it aside.'
        : '\`design_systems\` ignored on create \\u2014 it is an input of action "quickstart"; the new Artifact uses the design system you build it with.',
    );
  if (Ge?.err) (Ye ??= []).push(\`\${rds} \${Ge.err}\`);
  let { liveSubscription: yt, armingTranscript: Dn } = eh(
      Z,
      { title: DM(e.title ?? "") ?? void 0, publishContext: we, unattendedChainPublish: !1 },
      e,
      n,
    ),
    Kt = {
      ...Al(Z, void 0, _e, Ye),
      ...(yt !== void 0 && { liveSubscription: yt }),
      ...(Ge !== void 0 && { pinned: Ge.err === null }),
      ...ct,
    };
  return (to(Dn, Kt), { data: Kt });
}
// A publish naming \`type_url\` and \`file_path\` (the publish path's type leg,
// chunk 3199 ~13090–13130 and ~13781–13794): the type's refusals, which
// come before the file is read, and the create (\`Nf\`), which comes after
// and which the session's own publish then uploads the file to.
function __typeChecks(e) {
  let { file_path: ce, url: ne } = e,
    U = lko(e),
    V = g$(e),
    le = V !== void 0 ? Co(V) : null,
    Le = de().frozenArtifactTypes;
  if (Le?.typeCreateOn !== !0) throw new Tt(ids, "type_url_unavailable");
  if (le === null) throw new Tt("\`type_url\` must be an Artifact URL", "type_url_bad");
  if (ne !== void 0 || U !== void 0 || e.contract !== void 0 || e.deadline !== void 0 || ("force" in e && e.force === !0))
    throw new Tt(
      "a publish with \`type_url\` always creates a new Artifact whose page and settings come from the type \\u2014 remove \`url\`, \`capabilities\`, \`contract\`, \`deadline\`, and \`force\`",
      "type_url_stray_fields",
    );
  if (Um() !== null)
    throw new Tt("creating an Artifact from an Artifact type is not available in eval stub mode", "type_url_stub_mode");
  if (f3s(e) === "after_first_write")
    throw new Tt('\`auto_open\`: "after_first_write" has nothing to wait for with \`file_path\` \\u2014 remove it', "auto_open_with_files");
  let z = Ft(ce),
    T = de().createdFromType.get(z);
  if (T !== void 0 && T.typeSlug === le.slug)
    throw new Tt(
      \`an Artifact was already created from this type for \${_(ce)} this session: \${zA(T.slug)} \\u2014 omit \\\`type_url\\\` and pass that \\\`url\\\` to update it\`,
      "type_url_already_created",
    );
  return { le, z };
}
async function __createForPublish(e, n, o, confirmed) {
  let { le, z } = __typeChecks(e),
    P = [],
    y = { account: de().accountEpoch, conversation: de().conversationEpoch };
  let L = await df(le.slug, n);
  if (!L.ok) throw new Tt(L.err, "type_host_grant");
  let Nt = await Nf(le.slug, e.title, o?.requestId, n, P, y, confirmed);
  (de().createdFromType.set(z, { slug: Nt.slug, typeSlug: le.slug }), Xg(n, z, Nt, Nt.title));
  for (let f of P) f();
  return { created: Nt, path: z };
}
// The type leg once the upload ran (\`req.deployed\`: the new version, or
// the upload's error): the files-error record (\`Bf\`), else the created
// record the publish path returns (~14464).
async function __createdForPublish(e, n, req) {
  let Nt = req.created,
    z = req.path,
    x = req.deployed,
    y = { account: de().accountEpoch, conversation: de().conversationEpoch },
    o = { title: DM(e.title ?? "") ?? void 0, publishContext: fke(n).publishContext, unattendedChainPublish: !1 };
  if (x.err !== null) return Bf(Nt, z, x.err, o, e, n, y);
  let T = { ...Nt, version: x.version },
    L = await Hf(T, n, !1),
    { liveSubscription: oi, armingTranscript: io } = eh(T, o, e, n),
    j = {
      ...Al(T, z, "at_create", x.warnings.length > 0 ? x.warnings : void 0),
      ...(oi !== void 0 && { liveSubscription: oi }),
      ...(x.pinned !== void 0 && { pinned: x.pinned }),
      ...L,
    };
  return (to(io, j), { data: j });
}
function __createdText(e, n) {
  if (typeof e.files_error === "string") return iy(e, e.files_error);
  let U = Bc(e.url, "(unrecognized address)"),
    V = \`the Artifact type \${Bc(e.type?.url, "(unrecognized address)")} (release \${Yht(e.type?.release)})\`,
    le = kjo(e.warnings),
    Le =
      e.path !== void 0
        ? \` and published \${DFe(e.path)}\${typeof e.served_at === "string" ? \` (served at \${Cun([e.served_at])}) and any \\\`files\\\` listed\` : " (and any \\\`files\\\` listed)"} to it as its data\`
        : "",
    Q = oh(e),
    ge = knt(Q),
    ke = e.path === void 0 && Q.kind === "read" ? o2e(Q.text) : void 0,
    z = err(ke),
    je = Q.kind === "read" && Zyo(Q.text),
    Ae = !z && !nWd(ke) && e.path === void 0 && Q.kind === "read" && eSo(Q.text).has("write_db"),
    ye = Ae || z ? z3a(Nro(), SOn()) : null,
    ae = EHn() ? ', then pass \`action: "open"\` with its \`url\` so the user sees it (a script write does not open it)' : "",
    Ce = Wp("read_file action", () => "read action with a file \`path\`"),
    Oe = ih(e, U),
    Je =
      e.path !== void 0
        ? \`To update it, publish the same \\\`file_path\\\` again in this conversation, or pass \\\`url\\\`: \${_(U)} from another\${typeof e.served_root === "string" ? \`; either way with \\\`root\\\`: \${_(DFe(e.served_root))}, the folder its served path is relative to\` : typeof e.served_at === "string" ? \`; either way stating its served path in \\\`files\\\`: {\${Uu(e.served_at)}: \${_(DFe(e.path))}}\` : ""} \\u2014 without \\\`type_url\\\`, which would create another Artifact.\`
        : Oe !== void 0
          ? uZl(Oe, { instructionsBelow: Q.kind === "read", heldOpenAsked: e.auto_open === "after_first_write", openServed: EHn() })
          : z
            ? gSi(ke, U, { storeCall: tSo(ye), storeDescribed: je, read: Ce, pinned: Ame() })
            : Ae
              ? ye === "data" || ye === "write_db"
                ? \`This type's instructions fill it through its own store, not with its page or data files: write it \${trr(ye, U)}, as those instructions below describe (they cover only this Artifact's own content). Do not publish \\\`file_path\\\`/\\\`files\\\` to it as its content \\u2014 a file only where those instructions call for one (an uploaded image or font, a support file) \\u2014 and never index.html or any of the type's files.\`
                : ye === "run_script"
                  ? \`This type's instructions fill it through its own store, not with its page or data files, and no store-write call is served here. Only if the type declares endpoints (a handlers.js among the type's files above) can \\\`action: "run_script"\\\` with \\\`mode: "mutation"\\\` write that store through its db globals (\\\`get_endpoints\\\` first), passing \\\`url\\\`: \${_(U)}, as those instructions below describe (they cover only this Artifact's own content)\${ae}; otherwise it cannot be filled from here \\u2014 tell the user that, and offer what those instructions suggest instead if they cover this case. Do not publish \\\`file_path\\\`/\\\`files\\\` to it as its content, and never index.html or any of the type's files.\`
                  : "This type's instructions fill it through its own store, not with its page or data files, and this session offers no tool that writes an Artifact's store, so it cannot be filled from here \\u2014 tell the user that, and offer what those instructions below suggest instead if they cover this case (they cover only this Artifact's own content). Do not publish \`file_path\`/\`files\` to it as its content, and never index.html or any of the type's files."
              : \`What content it takes depends on the type\${Q.kind === "read" ? " \\u2014 follow its instructions below (they cover only this Artifact's own content)" : ""}. If it takes data files, publish one as \\\`file_path\\\` (more via \\\`files\\\`) with \\\`url\\\`: \${_(U)} and no \\\`type_url\\\` \\u2014 never index.html or any of the type's files.\`,
    rt = z ? ccs(ke, tSo(ye), je) : "",
    at = Pf(e.pinned),
    Qe =
      Q.kind === "read"
        ? " "
        : \`
\${dF}\`,
    ot = e.path === void 0 && Q.kind === "read" && Q.fromType && !Q.clipped ? Z3a(e.start_note) : "",
    Rt =
      (e.already_created === !0
        ? \`Created a new Artifact at \${U} (version \${Yht(e.version)}) from \${V} in an earlier attempt of this call. This attempt created nothing new\${e.path !== void 0 ? \`, and published \${DFe(e.path)} and any \\\`files\\\` to it\` : ""}.\`
        : \`Created a new Artifact at \${U} (version \${Yht(e.version)}) from \${V}\${Le}.\`) +
      \`\${e.path === void 0 && Oe !== void 0 ? "" : \`\${Qe}File names below are \${Eun}. Its own files\${Ae ? "" : z ? " (add yours under \\\`project/\\\`)" : " (publish over these, or add more)"}: \${Cun(e.own_files)}. The type's files (fixed on it, its page included): \${Cun(e.type_files, Tun)}.\`}\${le}\${so(e)}\${at}

\${Je} \${Dsa(V0e() ? "agent_scoped" : void 0, Qie())}\${ot === "" ? "" : e4a}\${ey(e)}\${vSi(e.viewer_note)}\${ge}\${rt}\${fu(e)}\${ot}\`;
  return Rt + wna(e, dEe - Rt.length).text;
}
function __text(e, n) {
  let main = __mainText(e, n);
  if (main !== null) return main.content;
  if ("created_from_type" in e) return __createdText(e, n);
  if ("artifact_types" in e) return Qg(e);
  if ("artifact_type" in e) return Df(e);
  if ("threads" in e) return Pa.threads(e, n).content;
  if ("replied" in e) return Pa.replied(e, n).content;
  if ("thread_resolved" in e) return Pa.thread_resolved(e, n).content;
  if ("watch" in e) return Qi.watch(e, n).content;
  if ("unwatch" in e) return Qi.unwatch(e, n).content;
  if ("resume_replies" in e) return Qi.resume_replies(e, n).content;
  if ("watches" in e) return Qi.watches(e, n).content;
  if ("db_read" in e) return Wsa.db_read(e, n).content;
  if ("db_profiles" in e) return K5l(e, n).content;
  if ("db_write" in e) return Wsa.db_write(e, n).content;
  return NKl(DKl(e), n).content;
}
// The tool's own \`call\` branches for \`list_files\`/\`read_file\` and
// \`delete\`, copied from it (\`P\`/\`H\`: the work its result runs once
// committed), and the text mapper's branches for their results.
async function __mainCall(e, n, o) {
  let P = [],
    N = () => {
      for (let T of P)
        try {
          T();
        } catch {}
    },
    H = (T) => (P.length === 0 ? T : { ...T, afterResultCommitted: N });
  /*@CALL:list_files,delete,list_assets,upload_asset@*/
  throw new Error(\`no branch of call for action \${e.action}\`);
}
function __mainText(e, n) {
  /*@MAP:file_list,file_read,files_read,artifact_delete,asset_list,asset_read,asset_upload,asset_delete@*/
  return null;
}
// The tool's \`validateInput\` for those actions: the edits refusal every
// action meets, then their own branches (\`h\`: the action, \`A\`: the url).
async function __mainValidateInput(tool, e, n) {
  let { action: h, url: A } = e,
    C = ug(e, n.toolUseId);
  if (C !== null) return C;
  /*@VALIDATE:list_files,delete,list_assets,upload_asset@*/
  return { result: !0 };
}
// The sub-tools of the actions this runtime carries (\`jp\`'s entries for
// them): their \`validateInput\` and \`call\`, emitted on their own.
var __subs = [
  { actions: ["comments", "reply", "resolve"], validateInput: __Fd_validateInput, call: __Fd_call },
  { actions: ["read_db", "write_db"], validateInput: __p9l_validateInput, call: __p9l_call },
  { actions: ["watch", "unwatch", "status", "resume_replies"], validateInput: __Ic_validateInput, call: __Ic_call },
  // The tool's own: its \`validateInput\` and the branches above.
  { actions: ["list_files", "read_file", "delete", "list_assets", "read_asset", "delete_asset", "upload_asset"], validateInput: __mainValidateInput, call: (tool, e, n, o) => __mainCall(e, n, o) },
];
function __sub(e) {
  return __subs.find((sub) => sub.actions.includes(e.action)) ?? null;
}
async function __run(req) {
  let e = req.input,
    n = __context(req),
    o = req.requestId === void 0 ? void 0 : { requestId: req.requestId };
  try {
    let out;
    if (req.phase === "typeChecks") return (__typeChecks(e), {});
    if (req.phase === "create") return await __createForPublish(e, n, o, req.createConfirmed === !0);
    if (req.phase === "created") out = await __createdForPublish(e, n, req);
    else if (e.action === "list_types") out = await __listTypes(e, n);
    else if (e.action === "describe_type") out = await __describeType(e, n);
    else if (e.action === "quickstart") {
      let checked = await MKl.validateInput(void 0, e);
      if (checked.result !== !0) return { invalid: checked.message, errorCode: checked.errorCode };
      out = await MKl.call({ tool: void 0 }, e, n);
    } else if (__sub(e) !== null) {
      let sub = __sub(e),
        checked = await sub.validateInput(pi, e, n);
      if (checked.result !== !0) return { invalid: checked.message, errorCode: checked.errorCode };
      // What the check stamped on the input (\`updatedInput\`'s markers)
      // reaches the call, not its validation.
      out = await sub.call(pi, req.markers === void 0 ? e : { ...e, ...req.markers }, n, o, void 0, { consentWriter: void 0, takenRepliesAsk: void 0 });
    } else out = await __createFromType(e, n, o, req.createConfirmed === !0);
    let text = __text(out.data, n.toolUseId);
    out.afterResultCommitted?.();
    return { data: out.data, text };
  } catch (err) {
    if (err instanceof Tt) return { error: err.message, reason: err.reasonCode };
    throw err;
  }
}
`;

// The tool's (`ra`) `call` branches for `actions` and its text mapper's
// branches for `keys`, as the chunk spells them: each top-level `if` of the
// method whose test names one of them.
async function methodBranches(meth, match) {
  const c = await load(3199);
  const d = c.defs.get("ra");
  const props = d.node.init.properties ?? d.node.init.arguments?.[0]?.properties;
  const m = props.find((p) => p.key && (p.key.name ?? p.key.value) === meth);
  const picked = m.body.body.filter((st) => st.type === "IfStatement" && match(c.src.slice(st.test.start, st.test.end)));
  return picked.map((st) => c.src.slice(st.start, st.end)).join("\n");
}
async function expand(code) {
  let out = code;
  for (const [whole, kind, list] of code.matchAll(/\/\*@(CALL|VALIDATE|MAP):([\w,]+)@\*\//g)) {
    const names = list.split(",");
    const named = (test) => names.some((name) => test.includes(`"${name}"`));
    const text =
      kind === "CALL"
        ? await methodBranches("call", named)
        : kind === "VALIDATE"
          ? await methodBranches("validateInput", named)
          : await methodBranches("mapToolResultToToolResultBlockParam", (test) => names.some((name) => test === `"${name}"in e`));
    if (text === "") throw new Error(`no branch for ${whole}`);
    out = out.replace(whole, () => text);
  }
  return out;
}

const mangle = (chunk, name) => `c${chunk}_${name}`;

// Resolves the snippet's free names in the tool chunk's scope, emits what
// they reach, and returns the snippet with every resolved name mangled.
async function snippet(chunk, code) {
  const ast = await babel.parsers.babel.parse(code, {});
  const refs = [];
  freeIds(ast.program, refs);
  const reps = [];
  for (const { node, shorthand } of refs) {
    const r = await resolve(chunk, node.name);
    if (!r) continue;
    let text;
    if (r.external) {
      // A module outside the bundle is the runtime's stand-in (a `module:*`
      // or `module:name` stop).
      const key = `${r.chunk}:${r.name}`;
      const whole = `${r.chunk}:*`;
      text = key in STOPS ? `(${STOPS[key]})` : whole in STOPS && r.name !== "*" ? `${STOPS[whole]}.${r.name}` : undefined;
      if (text === undefined) throw new Error(`external ${key} from the snippet`);
    } else {
      await build([[r.chunk, r.name]], STOPS);
      text = mangle(r.chunk, r.name);
    }
    reps.push({ start: node.start, end: node.end, text: shorthand ? `${node.name}: ${text}` : text });
  }
  reps.sort((a, b) => b.start - a.start);
  let out = code;
  for (const rp of reps) out = out.slice(0, rp.start) + rp.text + out.slice(rp.end);
  return out;
}

// Chunks the reached code imports at run time (\`await import(…)\`), by
// the bundle file name the code names: each export it reads, as the
// definition behind it. A \`null\` export is a no-op function: the clone
// has no state it would act on.
const NAME2IDX = JSON.parse(fs.readFileSync(`${process.env.ARTIFACT_CHUNKS}/name2idx.json`, "utf8"));
const DYNAMIC = {
  // The HTML parser comment anchors are matched against (chunk 3088's
  // re-export of chunk-6aksfq0q).
  "chunk-p7wakeyk": { parse: ["chunk-6aksfq0q", "_0c"] },
  // The parser's nesting budget (chunk 3087's re-export of chunk-22w1ekb3).
  "chunk-jmhhe3z8": { nestingBudgetExceeded: ["chunk-22w1ekb3", "g0c"] },
  // Taken-over auto-reply slugs: this build takes none over.
  "chunk-8bzcg4w1": { notifyTakenOverSlugStopped: null },
};
let order = await build([[508, "w"]], STOPS);
// The session's artifact registries the context carries (\`YRn\`).
await build([[1667, "YRn"]], STOPS);
for (const exports of Object.values(DYNAMIC))
  for (const target of Object.values(exports)) if (target !== null) await build([[NAME2IDX[target[0]], target[1]]], STOPS);
await emitMethodFn(3199, "ra", "getPath", "__ra_getPath");
for (const [chunk, obj] of [[3199, "Fd"], [3181, "p9l"], [3199, "Ic"]])
  for (const meth of ["validateInput", "call"]) await emitMethodFn(chunk, obj, meth, `__${obj}_${meth}`);
const tail = await snippet(3199, await expand(SNIPPET));
// The auto-reply composer (chunk 1320, 13bjv61g @345000656), for
// `src/tools/artifact_autoreact.rs`: `Un` (the reply-only composer) and `ad`
// (the edit-capable one) up to their model call (`yft`), which the host
// makes, and the reference's own steps around it. The cuts are taken from
// the chunk's text, so every prompt and limit is the bundle's own.
async function autoReplySnippet() {
  const c = await load(1320);
  const def = (name) => {
    const d = c.defs.get(name);
    if (d === undefined) throw new Error(`no definition 1320:${name}`);
    return d.src;
  };
  const at = (src, anchor, from = 0) => {
    const i = src.indexOf(anchor, from);
    if (i < 0) throw new Error(`no ${JSON.stringify(anchor.slice(0, 60))} in the auto-reply composer`);
    return i;
  };
  const system = (src) => src.slice(at(src, "systemPrompt:Md(") + "systemPrompt:Md(".length, at(src, "),thinkingConfig:"));
  const un = def("Un");
  const unHead = "async function Un(e){";
  if (!un.startsWith(unHead)) throw new Error("Un's head moved");
  // `Un` up to `y=Td(…)`: the request its `yft` call makes.
  const replyPrompt =
    `async function __arReplyPrompt(e){${un.slice(unHead.length, at(un, ",y=Td(t.abortController)"))}` +
    `;let L=h!==void 0&&zme(b);return{content:h===void 0?T:[{type:"text",text:h,...L&&{cache_control:Owe({ttl:dse("artifact_comment_reply")?"1h":void 0})}},{type:"text",text:T}],` +
    `system:${system(un)},model:b,maxTokens:U?Vs:Ks,...U&&{effort:sa},fence:g??null}}`;
  const ad = def("ad");
  const adHead = "async function ad(e,t,o,d,s){";
  if (!ad.startsWith(adHead)) throw new Error("ad's head moved");
  // `ad` up to its loop: the source block, the ask, and the fences.
  const editPrompt =
    `async function __arEditPrompt(e,t){${ad.slice(adHead.length, at(ad, ",M=()=>KJ()"))}` +
    `;let ne=gt();return{source:Z,ask:z,sourceFence:G,threadFence:T,hatch:b,cap:A,html:U,system:${system(ad)},model:ne,` +
    `...zme(ne)&&{cacheControl:Owe({ttl:dse("artifact_comment_reply")?"1h":void 0})},...da(ne)&&{effort:sa}}}`;
  // The loop's re-ask after a patch that did not apply.
  const retryAt = at(ad, "let Te=Dl(on,Zs)");
  const patchRetry = `function __arPatchRetry(on,we){let re;${ad.slice(retryAt, at(ad, ";continue}", retryAt))};return re}`;
  return `${replyPrompt}
${editPrompt}
${patchRetry}
var __arOrigins = new Map();
async function __autoReply(req) {
  let n = __context(req),
    e = req.args ?? {};
  switch (req.step) {
    case "reply_prompt":
      return await __arReplyPrompt({ ...e, context: n, pagesRead: [], anchorSnippetMemo: { resolved: !1 } });
    // \`Un\` after its call, and \`$s\`'s check of what it composed.
    case "reply_finish": {
      if (e.timedOut === !0) return Je;
      if (e.apiError === !0) return e.usageLimited === !0 ? { miss: "usage_limited" } : Je;
      if (e.stopReason === "max_tokens") return Je;
      let z = typeof e.text === "string" ? e.text.trim() || null : null;
      if (!z) return Je;
      if (typeof e.fence === "string" && z.includes(e.fence)) return Je;
      let t = Qt(z, Xht);
      return o3t(t) ? { miss: "failed", hidden: !0 } : { text: t };
    }
    case "editability": {
      let r = await od(e.slug, n, !1);
      return { ...r, ...(r.read !== void 0 && { pageForeign: R2e(r.read) }) };
    }
    case "edit_prompt":
      return await __arEditPrompt({ ...e, context: n, pagesRead: [], anchorSnippetMemo: { resolved: !1 } }, e.editability);
    case "edit_unavailable":
      return ((tt(e.slug).editUnavailable = { ver: e.ver, cap: Math.min(e.cap, ppr(gt())) }), null);
    case "decision":
      return { decision: nd(e.text) };
    case "unfence":
      return { text: Tr(e.text, e.sourceFence, e.threadFence) };
    case "reformat":
      return { text: td(e.text) };
    case "rewrite_reask":
      return { text: ed };
    case "patch":
      return Dpi(e.html, e.edits);
    case "patch_retry":
      return { text: __arPatchRetry(e.find, { reason: e.reason }) };
    case "hidden":
      return { hidden: o3t(e.text) };
    // \`ft\`'s marks around its call: the reply is the pipeline's own.
    case "origin_open": {
      bcs(e.toolUseId, e.slug);
      let y = e.declare === !0
          ? En({ slug: e.slug, threadId: e.threadId, expectedToolUseId: e.toolUseId })
          : e.continuesReplyId !== void 0
            ? En({ slug: e.slug, threadId: e.threadId, expectedToolUseId: e.toolUseId, continuesReplyId: e.continuesReplyId })
            : null,
        G = yWd({ slug: e.slug, threadId: e.threadId, expectedToolUseId: e.toolUseId });
      return (__arOrigins.set(e.toolUseId, { y, G }), null);
    }
    case "origin_close": {
      let o = __arOrigins.get(e.toolUseId);
      if (o === void 0) return null;
      __arOrigins.delete(e.toolUseId);
      if (o.y !== null) ur(o.y);
      return (kWd(o.G), kcs(e.toolUseId), { unconsumed: o.y !== null && !o.y.consumed });
    }
    case "recheck":
      return { answered: await wr({ recheck: { ownReplyIds: new Set(e.ownReplyIds), scanRowIds: new Set(e.scanRowIds) }, url: e.url, slug: e.slug, threadId: e.threadId, context: n, waited: !1 }) };
    case "resolve":
      return await mWd({ slug: e.slug, threadId: e.threadId, afterVersion: e.afterVersion, signal: n.abortController.signal, credentials: n.credentials });
    case "page_owns":
      return { owns: await uSo(e.slug, n) };
    case "hand_off":
      return cs(e);
    case "fail_kind":
      return { kind: id(e.denialKind) ?? sd(e.message ?? "") };
    case "texts":
      return { unapplied: cd, unappliedNotice: ld, refused: Rr, foreign: la, answered: ua, standing: fa, pageOwns: ha, jt: jt(e.ids ?? []), mt: mt(e.ids ?? []), ca: ca(), be: Be() };
  }
  throw new Error(\`no auto-reply step \${req.step}\`);
}
`;
}
const arTail = await snippet(1320, await autoReplySnippet());
order = await build([], STOPS);
const prelude = fs.readFileSync(new URL("./types_prelude.js", import.meta.url), "utf8");
const dynamic = (body) =>
  body.replace(/import\("\/\$bunfs\/root\/(chunk-\w+)\.js"\)/g, (whole, name) => {
    const exports = DYNAMIC[name];
    if (exports === undefined) throw new Error(`a dynamic import of ${name} has no entry in DYNAMIC`);
    const fields = Object.entries(exports).map(([key, target]) => `${key}: ${target === null ? "() => {}" : `c${NAME2IDX[target[0]]}_${target[1]}`}`);
    return `Promise.resolve({ ${fields.join(", ")} })`;
  });
// boa (0.22) miscompiles a `using` declaration (a binding its code block
// never gets). Every one the reached code holds is the slow-operation span
// (`gb`, chunk 49), whose disposable is a fixed no-op (`Gt` returns `Vt`),
// so it is bound with `const` and its no-op disposal dropped.
const noUsing = (body) => {
  const out = body.replace(/([{;])using ([\w$]+)=(c49_gb`)/g, "$1const $2=$3");
  const left = out.match(/[{;]using [\w$]+=.{0,40}/);
  if (left !== null) throw new Error(`a \`using\` declaration that is not the span: ${left[0]}`);
  return out;
};
const text = `// Generated from the Claude Code 2.1.337 bundle by assets/artifact/tool_def_gen/types_gen.mjs
// (scripts/probe_artifact_tool.py --regen); edit the generator, not this file.
${prelude}
${noUsing(dynamic(order.join("\n")))}
${tail}
${arTail}
var __state = c508_w();
globalThis.artifactTypesRun = function (req) {
  __in = req;
  __state.frozenArtifactTypes = req.frozenArtifactTypes;
  __state.accountEpoch = req.accountEpoch;
  __state.conversationEpoch = req.conversationEpoch;
  // Watches stopped from the tasks list latch the way \`rs\` latches them.
  for (const slug of req.liveStops ?? []) __state.durable.stopLatches.confirmStop(slug);
  // The auto-reply latches the session holds (\`src/tools/artifact_autoreact.rs\`):
  // stopped, paused by the interrupt, left behind, handed over, disarmed.
  const wakes = __state.wakes, latched = req.wakes ?? {};
  for (const [held, slugs] of [[wakes.stoppedSlugs, latched.stopped], [wakes.sweptSlugs, latched.swept], [wakes.orphanedSweptSlugs, latched.orphaned]]) {
    held.clear();
    for (const slug of slugs ?? []) held.add(slug);
  }
  wakes.yieldedSlugs.clear();
  for (const slug of latched.yielded ?? []) wakes.yieldedSlugs.set(slug, {});
  wakes.stopGenerations.clear();
  for (const [slug, generation] of Object.entries(latched.stopGenerations ?? {})) wakes.stopGenerations.set(slug, generation);
  // The stop generation this call's approval saw (\`resumeSights\`).
  if (latched.resumeSight !== void 0 && req.toolUseId !== void 0) wakes.resumeSights.note(req.toolUseId, latched.resumeSight.slug, latched.resumeSight.generation);
  __state.autoReact.userDisarmed = latched.disarmed === !0;
  return __run(req).then((answer) => JSON.stringify(answer));
};
// The auto-reply scan's read (\`Jht\`, chunk 1294), for
// \`src/tools/artifact_autoreact.rs\`: the threads as the reference parses them.
globalThis.artifactCommentsRead = function (req) {
  __in = req;
  __state.frozenArtifactTypes = req.frozenArtifactTypes;
  __state.accountEpoch = req.accountEpoch;
  __state.conversationEpoch = req.conversationEpoch;
  return c1294_Jht({ slug: req.slug, env: c253_qi() }, new AbortController().signal, void 0, req.feature, { skipBootProbe: req.skipBootProbe === !0 }).then((answer) => JSON.stringify(answer));
};
// The auto-reply composer's steps (\`__autoReply\`), for
// \`src/tools/artifact_autoreact.rs\`.
globalThis.artifactAutoReply = function (req) {
  __in = req;
  __state.frozenArtifactTypes = req.frozenArtifactTypes;
  __state.accountEpoch = req.accountEpoch;
  __state.conversationEpoch = req.conversationEpoch;
  return __autoReply(req).then((answer) => JSON.stringify(answer ?? null));
};
`;
fs.writeFileSync(process.argv[2], text);
console.log("defs", order.length, "bytes", text.length);
for (const want of (process.env.WHY ?? "").split(",").filter(Boolean)) {
  const chain = [];
  for (let k = want; k !== undefined; k = PARENT.get(k)) chain.push(k);
  console.log("WHY", chain.join(" < "));
}
