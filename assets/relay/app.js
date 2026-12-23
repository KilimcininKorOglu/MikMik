"use strict";

const API = "/client/v1";
const MAX_MESSAGE_BYTES = 5 * 1024 * 1024;
const LIST_EVERY = 5000;
const RETRY_AFTER = 3000;
const STATES = { idle: "Idle", running: "Working", waiting: "Waiting for you", offline: "Computer offline" };

const $ = (id) => document.getElementById(id);

/** Makes an element. A value from a session only ever becomes text. */
function make(tag, options = {}, ...children) {
  const { text, on, ...properties } = options;
  const element = Object.assign(document.createElement(tag), properties);
  if (text !== undefined) element.textContent = text;
  for (const [name, handler] of Object.entries(on || {})) element.addEventListener(name, handler);
  element.append(...children.filter(Boolean));
  return element;
}

async function call(method, path, body, raw) {
  const options = { method, headers: {} };
  if (raw) options.body = raw;
  else if (body) {
    options.body = JSON.stringify(body);
    options.headers["content-type"] = "application/json";
  }
  let response;
  try {
    response = await fetch(API + path, options);
  } catch {
    throw new Error("The relay does not answer. Check your connection.");
  }
  const answer = await response.json().catch(() => ({}));
  if (response.ok) return answer;
  const signedOut = response.status === 401 && path !== "/login" && path !== "/pair";
  if (signedOut) showSignIn("");
  const error = new Error(answer.error?.message || `The relay answered ${response.status}.`);
  error.status = response.status;
  throw error;
}

function deviceName() {
  const agent = navigator.userAgent;
  const find = (names) => (names.find(([pattern]) => pattern.test(agent)) || [null, ""])[1];
  const browser = find([[/Edg/, "Edge"], [/Firefox|FxiOS/, "Firefox"], [/Chrome|CriOS/, "Chrome"], [/Safari/, "Safari"]]);
  const system = find([[/iPhone/, "iPhone"], [/iPad/, "iPad"], [/Android/, "Android"], [/Mac OS/, "Mac"], [/Windows/, "Windows"], [/Linux/, "Linux"]]);
  return [browser || "Browser", system].filter(Boolean).join(" on ");
}

// Sign in

function showSignIn(error) {
  closeSession();
  $("workspace").hidden = true;
  $("sign-in").hidden = false;
  $("sign-in-error").textContent = error;
}

async function signIn(path, credential) {
  try {
    await call("POST", path, { ...credential, kind: "web", name: deviceName() });
    return true;
  } catch (error) {
    showSignIn(error.message);
    return false;
  }
}

$("sign-in-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const field = $("token");
  if (await signIn("/login", { token: field.value.trim() })) {
    field.value = "";
    route();
  }
});

// Navigation. The address holds the session, never a credential: a pairing
// code leaves the address before it is used.

async function route() {
  const address = new URLSearchParams(location.hash.slice(1));
  const code = address.get("pair");
  if (code) {
    address.delete("pair");
    history.replaceState(null, "", `${location.pathname}#${address}`);
    // A phone that scans a second code is already a device.
    const signedIn = (await fetch(`${API}/sessions`).catch(() => null))?.ok;
    if (!signedIn && !(await signIn("/pair", { code }))) return;
  }
  if (!(await loadSessions())) return;
  $("sign-in").hidden = true;
  $("workspace").hidden = false;
  if (address.has("session")) openSession(address.get("session"));
  else if (address.has("devices")) openDevices();
  else showPane("sessions");
}

function showPane(pane) {
  if (pane !== "session") closeSession();
  $("workspace").dataset.pane = pane;
}

window.addEventListener("hashchange", route);
$("open-devices").addEventListener("click", () => { location.hash = "devices"; });
for (const button of document.querySelectorAll("[data-back]")) {
  button.addEventListener("click", () => { location.hash = ""; });
}

// Session list

let sessions = [];

async function loadSessions() {
  try {
    ({ sessions } = await call("GET", "/sessions"));
    $("sessions-error").textContent = "";
  } catch (error) {
    $("sessions-error").textContent = error.message;
    return error.status !== 401;
  }
  drawSessions();
  return true;
}

function drawSessions() {
  $("sessions-empty").hidden = sessions.length > 0;
  $("sessions").replaceChildren(...sessions.map((session) => {
    const card = make("button", { type: "button", className: "card", on: { click: () => { location.hash = `session=${session.id}`; } } },
      make("strong", { text: session.title || "Untitled session" }),
      make("span", { className: "hint", text: [session.host, session.cwd].filter(Boolean).join(" · ") }),
      make("span", { className: `state ${session.status}`, text: STATES[session.status] || session.status }),
    );
    if (open && open.id === session.id) card.setAttribute("aria-current", "true");
    return make("li", {}, card);
  }));
}

setInterval(() => {
  if (!$("workspace").hidden && !document.hidden) loadSessions();
}, LIST_EVERY);

// Devices

async function openDevices() {
  showPane("devices");
  drawSessions();
  try {
    const { devices } = await call("GET", "/devices");
    $("device-list").replaceChildren(...devices.map(deviceRow));
    $("devices-error").textContent = "";
  } catch (error) {
    $("devices-error").textContent = error.message;
  }
}

function deviceRow(device) {
  const remove = make("button", { type: "button", className: "ghost danger", text: device.current ? "Sign out" : "Remove" });
  remove.addEventListener("click", async () => {
    remove.disabled = true;
    try {
      await call("DELETE", `/devices/${device.id}`);
      if (device.current) showSignIn("");
      else openDevices();
    } catch (error) {
      $("devices-error").textContent = error.message;
      remove.disabled = false;
    }
  });
  const added = new Date(device.created_at).toLocaleDateString();
  const facts = [device.current ? "This device" : "", `Added ${added}`].filter(Boolean).join(" · ");
  return make("li", { className: "card row" },
    make("span", {}, make("strong", { text: device.name }), make("br"), make("span", { className: "hint", text: facts })),
    remove,
  );
}

// Session

/** The open session: its stream, the last event it got and its elements. */
let open = null;

function closeSession() {
  if (!open) return;
  open.source?.close();
  clearTimeout(open.retry);
  open = null;
}

function openSession(id) {
  showPane("session");
  if (open?.id === id) return;
  closeSession();
  open = { id, last: "", tools: new Map(), approvals: new Map(), state: null, note: "", files: [] };
  const known = sessions.find((session) => session.id === id);
  $("session-title").textContent = known?.title || "Untitled session";
  $("session-facts").textContent = [known?.host, known?.cwd].filter(Boolean).join(" · ");
  $("stream").replaceChildren();
  $("approvals").replaceChildren();
  drawFiles();
  drawStatus();
  drawSessions();
  connect(open);
}

function connect(session) {
  const source = new EventSource(`${API}/sessions/${encodeURIComponent(session.id)}/events?after=${session.last || 0}`);
  session.source = source;
  for (const [kind, handle] of Object.entries(EVENTS)) {
    source.addEventListener(kind, (event) => {
      if (open !== session) return;
      session.last = event.lastEventId || session.last;
      const pinned = atBottom();
      handle(JSON.parse(event.data));
      if (pinned) toBottom();
    });
  }
  source.addEventListener("open", () => note(session, ""));
  source.addEventListener("error", () => {
    if (open !== session) return;
    note(session, "Connecting to the session…");
    // The browser retries a lost connection itself, but not a refused one.
    if (source.readyState !== EventSource.CLOSED) return;
    session.retry = setTimeout(async () => {
      const here = (await loadSessions()) && sessions.some((item) => item.id === session.id);
      if (open !== session) return;
      connect(session);
      if (!here) note(session, "This session is not connected to the relay.");
    }, RETRY_AFTER);
  });
}

function note(session, text) {
  session.note = text;
  if (open === session) drawStatus();
}

const EVENTS = {
  reset() {
    open.tools.clear();
    open.approvals.clear();
    $("stream").replaceChildren();
    $("approvals").replaceChildren();
  },
  title({ title }) {
    $("session-title").textContent = title || "Untitled session";
  },
  state(state) {
    open.state = state;
    drawStatus();
  },
  message: drawMessage,
  approval(approval) {
    const card = approvalCard(approval);
    const old = open.approvals.get(approval.request_id);
    if (old) old.replaceWith(card);
    else $("approvals").append(card);
    open.approvals.set(approval.request_id, card);
  },
  approval_closed({ request_id }) {
    open.approvals.get(request_id)?.remove();
    open.approvals.delete(request_id);
  },
  turn_end({ is_error, text }) {
    if (is_error) $("stream").append(make("p", { className: "error", text: text || "The turn ended with an error." }));
  },
};

function drawStatus() {
  const state = open.state || {};
  const busy = state.status === "running" || state.status === "waiting";
  $("stop").hidden = !busy;
  const used = state.context?.used_tokens;
  const max = state.context?.max_tokens;
  const context = used && max ? `${Math.round((used / max) * 100)}% context` : "";
  const facts = [STATES[state.status], state.model, state.permission_mode, context].filter(Boolean).join(" · ");
  const waits = state.status === "offline" ? "Messages wait until the computer is back." : "";
  $("session-status").textContent = open.note || [facts, waits].filter(Boolean).join(". ");
}

const atBottom = () => {
  const stream = $("stream");
  return stream.scrollHeight - stream.scrollTop - stream.clientHeight < 80;
};
const toBottom = () => { $("stream").scrollTop = $("stream").scrollHeight; };

// Messages

function drawMessage({ role, blocks, parent_tool_use_id }) {
  const parent = parent_tool_use_id && open.tools.get(parent_tool_use_id);
  const target = parent ? parent.querySelector(":scope > .nested") : $("stream");
  let bubble = null;
  for (const block of blocks) {
    if (block.type === "tool_use" || block.type === "tool_result") {
      bubble = null;
      drawTool(block, target);
      continue;
    }
    if (!bubble) {
      bubble = make("div", { className: `message ${role}` });
      target.append(bubble);
    }
    bubble.append(block.type === "file" ? make("p", { className: "hint", text: `Attached: ${block.name}` }) : prose(block));
  }
}

function drawTool(block, target) {
  const id = block.type === "tool_use" ? block.id : block.tool_use_id;
  let tool = open.tools.get(id);
  if (!tool) {
    tool = make("details", { className: "tool" }, make("summary", { text: "Tool result" }), make("div", { className: "nested" }));
    open.tools.set(id, tool);
    target.append(tool);
  }
  if (block.type === "tool_use") {
    const detail = brief(block.input);
    tool.querySelector("summary").textContent = detail ? `${block.name}  ${detail}` : block.name;
    tool.querySelector(":scope > .nested").before(make("pre", { text: readable(block.input) + cutNote(block.truncated) }));
    return;
  }
  tool.classList.add(block.is_error ? "failed" : "done");
  tool.append(make("pre", { text: (block.text || "(no output)") + cutNote(block.truncated) }));
}

const cutNote = (truncated) => (truncated ? "\n… (cut)" : "");

/** The one field that tells calls of the same tool apart. */
function brief(input) {
  const key = ["command", "file_path", "path", "pattern", "url", "query", "description", "prompt"].find((name) => typeof input?.[name] === "string");
  const line = key ? input[key].split("\n")[0] : "";
  return line.length > 120 ? `${line.slice(0, 120)}…` : line;
}

function readable(input) {
  const fields = Object.entries(input || {});
  return fields.map(([name, value]) => {
    const text = typeof value === "string" ? value : JSON.stringify(value, null, 2);
    return text.includes("\n") ? `${name}:\n${text}` : `${name}: ${text}`;
  }).join("\n") || "(no input)";
}

/** Shows code fences, inline code and bold text. Everything else stays as it is. */
function prose({ text, truncated }) {
  const body = make("div", { className: "text" });
  text.split(/^```[^\n]*\n?/m).forEach((part, index) => {
    if (index % 2) body.append(make("pre", { text: part.replace(/\n$/, "") }));
    else body.append(...inline(part.replace(/^\n+|\n+$/g, "")));
  });
  if (truncated) body.append(make("span", { className: "hint", text: " … (cut)" }));
  return body;
}

function inline(text) {
  return text.split(/(`[^`\n]+`|\*\*[^*\n]+\*\*)/).filter(Boolean).map((part) => {
    if (/^`[^`]+`$/.test(part)) return make("code", { text: part.slice(1, -1) });
    if (/^\*\*[^*]+\*\*$/.test(part)) return make("strong", { text: part.slice(2, -2) });
    return document.createTextNode(part);
  });
}

// Requests that wait for an answer

function approvalCard(approval) {
  const card = make("form", { className: "approval" });
  const error = make("p", { className: "error" });
  error.setAttribute("role", "alert");
  const decide = async (answer) => {
    const session = open;
    for (const button of card.querySelectorAll("button")) button.disabled = true;
    try {
      await call("POST", `/sessions/${session.id}/permissions/${encodeURIComponent(approval.request_id)}`, answer);
    } catch (problem) {
      error.textContent = problem.message;
      for (const button of card.querySelectorAll("button")) button.disabled = false;
    }
  };
  const draw = { question: questionCard, plan: planCard }[approval.kind] || toolCard;
  draw(card, approval, decide, error);
  return card;
}

function button(text, className, action) {
  return make("button", { type: "button", text, className, on: { click: action } });
}

function toolCard(card, approval, decide, error) {
  card.addEventListener("submit", (event) => event.preventDefault());
  card.append(
    make("strong", { text: `Allow ${approval.title}?` }),
    ...[approval.description, approval.path].filter(Boolean).map((text) => make("p", { className: "hint", text })),
    make("pre", { text: readable(approval.input) + cutNote(approval.input_truncated) }),
    error,
    make("div", { className: "actions" },
      button("Allow once", "", () => decide({ decision: "allow" })),
      approval.can_allow_session && button("Allow for this session", "ghost", () => decide({ decision: "allow_session" })),
      button("Deny", "ghost danger", () => decide({ decision: "deny" })),
    ),
  );
}

function planCard(card, approval, decide, error) {
  const plan = approval.input?.plan;
  const reason = make("input", { type: "text", placeholder: "What should change? (optional)" });
  reason.setAttribute("aria-label", "What should change?");
  card.addEventListener("submit", (event) => event.preventDefault());
  card.append(
    make("strong", { text: "Start with this plan?" }),
    make("pre", { text: (typeof plan === "string" ? plan : readable(approval.input)) + cutNote(approval.input_truncated) }),
    reason,
    error,
    make("div", { className: "actions" },
      button("Approve the plan", "", () => decide({ decision: "allow" })),
      button("Keep planning", "ghost", () => decide({ decision: "deny", message: reason.value.trim() })),
    ),
  );
}

function questionCard(card, approval, decide, error) {
  const questions = (approval.input?.questions || []).map((question, index) => questionField(question, `${approval.request_id}-${index}`));
  card.addEventListener("submit", (event) => {
    event.preventDefault();
    const answers = Object.fromEntries(questions.map(({ question, read }) => [question, read()]));
    if (Object.values(answers).some((answer) => answer.length === 0)) {
      error.textContent = "Answer each question.";
      return;
    }
    decide({ decision: "allow", answers });
  });
  card.append(
    ...questions.map(({ field }) => field),
    error,
    make("div", { className: "actions" },
      make("button", { type: "submit", text: "Send the answer" }),
      button("Do not answer", "ghost", () => decide({ decision: "deny" })),
    ),
  );
}

function questionField({ question, options, multiSelect }, name) {
  const type = multiSelect ? "checkbox" : "radio";
  const choices = (options || []).map((option) => {
    const input = make("input", { type, name, value: option.label });
    const label = make("span", {}, option.label, option.description && make("span", { className: "hint", text: ` ${option.description}` }));
    return { input, row: make("label", { className: "option" }, input, label) };
  });
  const other = make("input", { type: "text", placeholder: "Another answer" });
  other.setAttribute("aria-label", `Another answer: ${question}`);
  other.addEventListener("input", () => {
    if (!multiSelect && other.value.trim()) for (const { input } of choices) input.checked = false;
  });
  for (const { input } of choices) {
    input.addEventListener("change", () => { if (!multiSelect) other.value = ""; });
  }
  const read = () => {
    const picked = choices.filter(({ input }) => input.checked).map(({ input }) => input.value);
    const typed = other.value.trim();
    return typed ? [...picked, typed] : picked;
  };
  return { question, read, field: make("fieldset", {}, make("legend", { text: question }), ...choices.map(({ row }) => row), other) };
}

// Composer

function drawFiles() {
  $("attachments").replaceChildren(...open.files.map((file, index) => {
    const remove = button(`${file.name} ×`, "ghost", () => {
      open.files.splice(index, 1);
      drawFiles();
    });
    remove.setAttribute("aria-label", `Remove ${file.name}`);
    return make("li", {}, remove);
  }));
}

$("files").addEventListener("change", (event) => {
  const files = [...open.files, ...event.target.files];
  event.target.value = "";
  if (files.reduce((sum, file) => sum + file.size, 0) > MAX_MESSAGE_BYTES) {
    note(open, "The files of a message take at most 5 MB.");
    return;
  }
  open.files = files;
  note(open, "");
  drawFiles();
});

function fitText() {
  const field = $("text");
  field.style.height = "auto";
  field.style.height = `${field.scrollHeight + 2}px`;
}

$("text").addEventListener("input", fitText);
$("text").addEventListener("keydown", (event) => {
  const keyboard = matchMedia("(pointer: fine)").matches;
  if (event.key !== "Enter" || event.shiftKey || event.isComposing || !keyboard) return;
  event.preventDefault();
  $("composer").requestSubmit();
});

async function send(session, text) {
  const files = [];
  for (const file of session.files) {
    const answer = await call("POST", `/sessions/${session.id}/files?name=${encodeURIComponent(file.name)}`, null, file);
    files.push(answer.file.id);
  }
  // A second try of the same message keeps its id, so it cannot arrive twice.
  if (session.draft?.text !== text) session.draft = { text, id: crypto.randomUUID() };
  await call("POST", `/sessions/${session.id}/messages`, { id: session.draft.id, text, files });
  session.draft = null;
  session.files = [];
}

$("composer").addEventListener("submit", async (event) => {
  event.preventDefault();
  const session = open;
  const field = $("text");
  const text = field.value;
  if (!session || $("send").disabled || (!text.trim() && !session.files.length)) return;
  $("send").disabled = true;
  try {
    await send(session, text);
    if (open === session) {
      if (field.value === text) field.value = "";
      fitText();
      drawFiles();
      toBottom();
      note(session, "");
    }
  } catch (error) {
    note(session, error.message);
  } finally {
    $("send").disabled = false;
  }
});

$("stop").addEventListener("click", async () => {
  const session = open;
  try {
    await call("POST", `/sessions/${session.id}/interrupt`);
  } catch (error) {
    note(session, error.message);
  }
});

route();
