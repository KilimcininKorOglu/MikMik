#!/usr/bin/env python3
"""eligibility.py - the steps of the ZDR eligibility check that handle customer names or Anthropic's list.

Run it in your own terminal, from the project's root folder, not in Claude Code. Needs only Python 3.8+.

    eligibility.py guide               walk through all the steps, picking up where you stopped

Each step also runs alone:

    eligibility.py get-list [FILE]     download the newest list, or take the file from your account team
    eligibility.py export              run the application's export and keep its result as customers.csv
    eligibility.py match [--by-hand]   match customers.csv against the list and write review.csv
                                       (--by-hand: leave every decision to you, for another matching tool)
    eligibility.py record              open review.csv while you review it, then turn your decisions into results.csv after you type yes
    eligibility.py load [--write]      after you type yes, try results.csv on the application's loader (--write: for real)
    eligibility.py mark [COUNT]        after you type yes, mark the customers you found on the list (or only COUNT of them)
    eligibility.py unmark              after you type moved and yes, remove the marks of customers no longer eligible
    eligibility.py done WHAT           after you type yes, note that you finished terms, deploy, workspaces, or access

Its files are in ~/zdr-eligibility-private/. On macOS and Linux, between runs and while it waits for you, it removes read
permission from those with names (chmod 600 opens one). It also writes the project's zdr-eligibility/status.txt and
status.js, which have counts and the next step.
It uses ANTHROPIC_API_KEY (with ANTHROPIC_WORKSPACE_ID) if set, otherwise your ant sign-in, and ANTHROPIC_BASE_URL if set.
It doesn't pass ANTHROPIC_ or CLAUDE_ keys, tokens and headers to the application's commands.

It reads the project's zdr-eligibility/api.json, the commands in plan.json and the steps in CHECKLIST.md.

names.csv is optional: your own file, where the application lacks these values. Its filled-in rows replace the export's:
    customer_id, legal_name, domain (the company's primary domain), confirmed (yes only if the row is one legal
    entity and both values come from your agreement or your own verification; otherwise no)
"""
import sys

if not (sys.flags.isolated or getattr(sys.flags, "safe_path", False)):
    del sys.path[0]  # a file beside this script must not replace a standard module
import collections, contextlib, csv, datetime, hashlib, http.client, io, itertools, json, os, pathlib, re, secrets, shutil, signal, ssl, subprocess, textwrap, time, traceback, unicodedata
import urllib.error, urllib.request
from urllib.parse import urlsplit

fcntl = __import__("fcntl") if os.name == "posix" else None

API = "https://api.anthropic.com"
DOCS = "https://platform.claude.com/docs/en/manage-claude/user-profiles"
PROJECT = "zdr-eligibility"
PRIVATE = os.path.join(os.path.expanduser("~"), "zdr-eligibility-private")
CUSTOMERS = ["customer_id", "profile_id", "legal_name", "domain", "confirmed"]
RESULTS = ["customer_id", "eligible", "basis", "reference", "decided_on"]
REVIEW = ["row", "decision", "criteria", "why", "customer_id", "legal_name", "domain", "name_on_list", "domain_on_list"]
PERSONAL = set("gmail.com googlemail.com outlook.com hotmail.com live.com msn.com yahoo.com ymail.com icloud.com me.com mac.com "
               "aol.com proton.me protonmail.com pm.me gmx.com gmx.de gmx.net web.de mail.com mail.ru yandex.ru yandex.com "
               "zoho.com fastmail.com hey.com qq.com 163.com 126.com naver.com".split())
FORMS = r"(?: (?:inc|incorporated|llc|llp|lp|ltd|limited|corp|corporation|co|company|plc|gmbh|ag|sa|sas|bv|nv|ab|oy|pty|pte|kk))+$"
BOTH, OTHER_NAME, NAME_ONLY, NONE = "domain and name match", "domain matches but name differs", "only the name matches", "no match"
OWN_TOOL, DROPPED, GONE = "your own match", "no longer on the list", "no longer in your export"
STRAIGHT = {0x2018: "'", 0x2019: "'", 0x201c: '"', 0x201d: '"', 0x2013: "-", 0x2014: "-"}
FINISHED = "the checklist's Later part, on a new list version or for new customers"
REST = "checklist step 7 if routing is still off"
STAGES = ["Terms", "Deploy", "Check", "Workspaces", "Access", "Marks", "Routing"]
LATER = 8  # the checklist's part after step 7, which has no number
DOCS_FIRST = {1: "terms", 4: "workspaces", 5: "access"}
STOPPED = "Stopped. Nothing was changed."
SAID = {"terms": "you accepted the terms for your customers' traffic", "deploy": "your engineer reviewed, deployed and migrated the code, with routing off",
        "workspaces": "you set up the workspaces as the docs, or the instructions you were given, say", "access": "you confirmed that access to ZDR is on, as checklist step 5 says"}
HELP = {400: "the beta header is missing, the version isn't published, your organization has no access to the list, or it's a test organization",
        401: "the credential was refused or lacks the developer scope, so sign in again with the right workspace or check the key",
        403: "the credential lacks the developer role, or your organization doesn't have access yet. Check that you accepted the terms and that "
             "the credential belongs to the organization that serves your customers. If it continues, ask your account team",
        404: "Anthropic found no such version or profile, so run it again, then ask your account team",
        429: "too many requests, so wait a minute and run it again", 503: "Anthropic was unavailable, so run it again"}
WAIT = time.sleep
AGENT = {"user-agent": "customer-zdr-eligibility"}  # the docs site refuses Python's default user agent


def private(name):
    return os.path.join(PRIVATE, name)


def write(path, data):
    """Replaces the file in one step, readable by its owner only."""
    if os.path.lexists(path + ".new"):
        os.remove(path + ".new")
    with open(os.open(path + ".new", os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_BINARY", 0), 0o600), "wb") as f:
        f.write(data)
    os.replace(path + ".new", path)


def save(state):
    write(private("state.json"), json.dumps(state).encode())


def read_csv(name, columns=None):
    """Returns the header and rows, however a spreadsheet or shell saved the file."""
    try:
        with open(private(name), "rb") as f:
            raw = f.read()
    except FileNotFoundError:
        sys.exit("%s is missing." % private(name))
    try:
        text = raw.decode("utf-16" if raw[:2] in (b"\xff\xfe", b"\xfe\xff") else "utf-8-sig")
    except UnicodeDecodeError:
        sys.exit("%s isn't UTF-8. Save it as CSV UTF-8." % name)
    first = text.split("\n", 1)[0]
    lines = list(filter(any, ([cell.strip() for cell in line] for line in csv.reader(
        io.StringIO(text, newline=""), delimiter=max(",;\t", key=first.count)))))
    header = lines[0] if lines else []
    if not header or set(columns or []) - set(header):
        sys.exit("The first line of %s must name its columns%s." % (name, ": " + ",".join(columns) if columns else ""))
    return header, [collections.defaultdict(str, zip(header, line)) for line in lines[1:]]


def csv_bytes(columns, rows, spreadsheet=False):
    out = io.StringIO(newline="")
    writer = csv.writer(out, lineterminator="\n")
    for row in [dict(zip(columns, columns))] + rows:  # a spreadsheet runs a cell that starts with = + - or @
        writer.writerow([re.sub(r"^(?=[=+@-])", "'", row[c]) if spreadsheet else row[c] for c in columns])
    return out.getvalue().encode("utf-8-sig" if spreadsheet else "utf-8")


def unquoted(cell):
    return re.sub(r"^'(?=[=+@-])", "", cell)


def exact(name):
    return " ".join(re.sub(r"[\W_]+", " ", unicodedata.normalize("NFKC", name).casefold().replace(".", "")).split())


def domains(text):
    found = set()
    for one in re.split(r"[\s,;|]+", text.lower()):
        one = re.sub(r"^www\.", "", re.split(r"[/:?#]", re.sub(r"^\w+://", "", one).rsplit("@", 1)[-1])[0]).strip(".")
        try:
            one = one.encode("idna").decode()
        except UnicodeError:
            continue
        if "." in one and one not in PERSONAL:
            found.add(one)
    return found


def an_id(value):
    return isinstance(value, str) and re.fullmatch(r"[\w-]{1,80}", value, re.A) is not None


def paint(text, code):
    plain = "NO_COLOR" in os.environ or os.environ.get("TERM") == "dumb" or not sys.stdout.isatty() or (os.name != "posix" and "WT_SESSION" not in os.environ)
    return text if plain else "\x1b[%sm%s\x1b[0m" % (code, text)


def wrap(text, first="", rest=""):
    width = max(40, min(shutil.get_terminal_size().columns - 1, 100))
    return "\n".join(textwrap.fill(line, width, initial_indent=first, subsequent_indent=rest or re.match(" *", first + line)[0],
                                   break_long_words=False, break_on_hyphens=False) for line in text.split("\n"))


def typed(prompt, but=""):
    """A person can leave a prompt open for days, so the files are locked while it waits."""
    lock(0, but)
    answer = input(prompt).strip()
    lock(0o600)
    return answer


def ask(text, word):
    print(wrap(text))
    if typed("Type %s to go on: " % word).lower() != word:
        sys.exit(STOPPED)


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


class Api:
    def __init__(self, state):
        try:
            with open(os.path.join(PROJECT, "api.json"), encoding="utf-8-sig") as f:
                values = json.load(f)
            if not (values["policy"] and values["beta"]):  # the docs have no sample requests
                values["policy"] = typed("Policy name of the list, from the docs page on eligibility: ")
                values["beta"] = typed("Beta header for the list, from the same page: ")
                if not (an_id(values["policy"]) and an_id(values["beta"])):
                    sys.exit("Those aren't a policy name and a beta header. They're on the docs page on eligibility. With a list file "
                             "from your account team, choose file in the guide.")
                write(os.path.join(PROJECT, "api.json"), json.dumps(values, indent=1).encode())
                print("Saved in zdr-eligibility/api.json. Commit and deploy it, so that the watch can read it.")
            self.policy, self.beta, self.version = values["policy"], values["beta"], values["version"]
        except (OSError, ValueError, KeyError, TypeError, AttributeError):
            self.policy = self.beta = self.version = None
        if not all(map(an_id, (self.policy, self.beta, self.version))):
            sys.exit("zdr-eligibility/api.json needs policy, beta and version from the docs page. Ask Claude to write it.")
        if state["marks"] and state["policy"] != self.policy:
            sys.exit("Your marks were made under policy %s, but api.json has %s. Ask your account team." % (state["policy"], self.policy))
        state["policy"] = self.policy
        self.base = re.sub(r"(/v1)?/*$", "", os.environ.get("ANTHROPIC_BASE_URL") or API)
        url, self.key, self.token, self.fetched = urlsplit(self.base), os.environ.get("ANTHROPIC_API_KEY", "").strip(), "", 0
        self.sign_in, local = [], url.hostname in ("localhost", "127.0.0.1", "::1")
        if url.username or url.query or not (url.scheme == "https" or (url.scheme == "http" and local)):
            sys.exit("ANTHROPIC_BASE_URL must be a plain https address.")
        self.shown = "%s, policy %s, with %s" % (self.base, self.policy, "the key in ANTHROPIC_API_KEY" if self.key else "your ant sign-in")
        self.opener = urllib.request.build_opener(NoRedirect, *([urllib.request.ProxyHandler({})] if local else []))
        if self.base != API:
            ask("ANTHROPIC_BASE_URL sends your credential to %s, not %s." % (self.base, API), "yes")

    def credential(self):
        if self.key:
            workspace = os.environ.get("ANTHROPIC_WORKSPACE_ID", "").strip()  # a key for the whole organization needs one
            return dict({"x-api-key": self.key}, **({"anthropic-workspace-id": workspace} if workspace else {}))
        if time.time() - self.fetched > 240:  # a long run outlasts one token
            try:
                ant = [os.path.join(d, n) for d in os.get_exec_path() for n in ("ant", "ant.exe")  # never the current folder's
                       if os.path.isabs(d) and os.path.isfile(os.path.join(d, n))]
                self.token = subprocess.run([ant[0], "auth", "print-credentials", "--access-token"], check=True,
                                            stdout=subprocess.PIPE, text=True).stdout.strip()
            except (IndexError, OSError, subprocess.CalledProcessError):
                sys.exit("No credential: run ant auth login, or set ANTHROPIC_API_KEY to a key with the developer role.")
            self.fetched = time.time()
        return {"authorization": "Bearer " + self.token}

    def call(self, path, body=None, most=1 << 22):
        """Returns the status (0 if unknown) and the reply's bytes. The reply can hold a name, so it is never printed."""
        status, reply = 0, b""
        if not re.fullmatch(r"/[\w-]+|/eligibility_lists(/[\w-]+/content|\?policy=[\w-]+&limit=1)", path, re.A):
            sys.exit("Stopped, because an ID in state.json is damaged.")
        for attempt in range(3):
            self.tries = attempt + 1
            headers = dict(self.credential(), **{"anthropic-version": self.version, "anthropic-beta": ",".join([self.beta] + self.sign_in)})
            data = None if body is None else json.dumps(body).encode()
            headers.update({"content-type": "application/json"} if data else {})
            wait = 2 << attempt
            try:
                with self.opener.open(urllib.request.Request(self.base + "/v1/user_profiles" + path, data, headers), timeout=120) as r:
                    return r.status, r.read(most)
            except urllib.error.HTTPError as e:
                status, after = e.code, e.headers.get("retry-after", "")
                if status == 401 and not self.key and not self.sign_in:  # some routes want this beta with a sign-in token
                    self.sign_in = ["oauth-2025-04-20"]
                    return self.call(path, body, most)
                if status != 429 and status < 500:
                    break
                wait = min(int(after), 300) if after.isdigit() else 60 if status == 429 else wait
            except (OSError, http.client.HTTPException) as e:
                if isinstance(getattr(e, "reason", None), ssl.SSLCertVerificationError):
                    sys.exit("Python couldn't verify the server's certificate. With Python from python.org on macOS, run its Install Certificates.command.")
                status = 0
            if attempt < 2:
                WAIT(wait)
        return status, reply

    def json(self, path, **options):
        status, reply = self.call(path, **options)
        try:
            body = json.loads(reply)
        except ValueError:
            body = None
        return (status, body) if isinstance(body, dict) else (0 if status == 200 else status, {})

    def newest(self):
        status, body = self.json("/eligibility_lists?policy=%s&limit=1" % self.policy)
        if status == 404:
            sys.exit("Your organization doesn't have access to the list yet (404). Check that you accepted the terms and that the credential belongs "
                     "to the organization that serves your customers. Access can take a few minutes. If it continues, ask your account team.")
        if status == 200 and not body.get("data"):
            sys.exit("No list is published for your organization. Ask your account team.")
        if status != 200 or not an_id(body["data"][0].get("id")):
            sys.exit("Couldn't find the newest version: " + problem(status))
        return body["data"][0]


def quote(heading, name="eligib", whole=False):
    """One section of a page that the docs link to, as it reads now, without code samples, and with links to docs pages cut to their text.
    With whole, its subsections too. None or "" if it can't be read."""
    fetch = lambda url: urllib.request.build_opener(NoRedirect).open(
        urllib.request.Request(url + ".md", headers=AGENT), timeout=30).read(1 << 20).decode("utf-8", "replace")
    try:
        url = re.search(re.escape(DOCS) + r"/[\w-]*%s[\w-]*" % name, fetch(DOCS), re.A)[0]
        page = fetch(url)
    except TypeError:
        return None
    except (OSError, http.client.HTTPException) as e:
        print("Couldn't read the docs at %s (error: %s), so try again later." % (  # the error's text could hold a proxy password
            DOCS, getattr(e, "code", None) or type(getattr(e, "reason", e)).__name__))
        return None
    page = re.sub(r'(?m)^ {0,8}<Step title="([^"\n]{1,200})".*', r"Step: \1", page)
    page = re.sub(r"\[([^][\n]{1,200})\]\((?:https://platform\.claude\.com/docs/[^()\s]{1,300}|([^()\s]{1,300}))\)", lambda m: m[1] + " (%s)" % m[2] * bool(m[2]), page)
    page = re.sub(r"(?ms)^ *```.*?^ *```[^\n]*$|</?[A-Z][^<>\n]{0,300}>|^ *</?[a-z][^<>\n]{0,300}>[ \t]*$", "", page)
    start = re.search(r"(?im)^(#+) [^\n]{0,200}%s[^\n]{0,200}\n" % heading, page)
    found = start and re.match(r"(?ms)(.+?)(?=^#%s |\Z)" % ("{1,%d}" % len(start[1]) if whole else "+"), page[start.end():])
    text = re.sub(r"[^\n\x20-\x7e]", "?", re.sub(r"\n\s*\n", "\n\n", found[1].strip().translate(STRAIGHT))) if found else ""
    return text and "From %s:\n\n%s\n" % (url, text if len(text) <= 6000 else text[:6000] + " ... (the rest is on the page)")


def problem(status):
    return "%s (%s)" % (HELP.get(status, "no usable reply, so run it again"), status or "no HTTP status")


def many(number, noun="customer"):
    return "%d %s%s" % (number, noun, "" if number == 1 else "s")


def get_list(state, args):
    if args:
        try:
            with open(args[0], "rb") as f:
                data = f.read()
        except OSError:
            sys.exit("Can't read that file. Check the path.")
        label = typed("Version ID of this file, from your account team: ")
        held = {"version": "%s (file, SHA-256 %s)" % (label, hashlib.sha256(data).hexdigest()[:12]), "api": False}
    else:
        api = Api(state)
        print("Asking " + api.shown)
        newest = api.newest()
        held, state["newest"] = {"version": newest["id"], "api": True}, newest["id"]
        if held == state.get("list") and os.path.exists(private("list.csv")):
            return print("You already have the newest version, %s." % newest["id"])
        for attempt in range(2):
            status, data = api.call("/eligibility_lists/%s/content" % newest["id"], most=newest["file"]["size_bytes"] + 1)
            if status != 200:
                sys.exit("Couldn't download the list: " + problem(status))
            if len(data) == newest["file"]["size_bytes"] and hashlib.sha256(data).hexdigest() == newest["file"]["sha256"]:
                break
        else:
            sys.exit("The download's size or SHA-256 hash was wrong twice, so it wasn't kept. Run it again.")
    write(private("list.csv"), data)
    state.update({"list": held, "match": None})
    print(wrap("Saved version %s. The list is confidential. Use it only to check eligibility, and share it only with the people in your "
          "organization who need it for that." % held["version"]))


def run(state, name, given):
    """Runs one of the application's commands, after a typed yes. Returns its output."""
    try:
        with open(os.path.join(PROJECT, "plan.json"), encoding="utf-8-sig") as f:
            line = json.load(f)["commands"][name].replace("{env}", "").strip()
    except (OSError, ValueError, KeyError, TypeError, AttributeError):
        sys.exit("zdr-eligibility/plan.json has no %s command. Ask Claude to write it." % name)
    print("This runs %s" % ascii(line))  # not wrapped, so the spacing shown is the spacing that runs
    ask({"export": "It reads your customers into the private folder.", "load": "It's a dry run. It counts the customers who would gain or lose eligibility.",
         "load_write": "It changes the application's record."}[name], "yes")
    lock(0)
    env = {k: v for k, v in os.environ.items() if k != "ANTHROPIC_WORKSPACE_ID" and not re.fullmatch(r"(ANTHROPIC|CLAUDE)_\w*(KEY|TOKEN|HEADERS)", k)}
    done = subprocess.run(line, shell=True, input=given, stdout=subprocess.PIPE, env=env)
    lock(0o600)
    out = done.stdout.decode(errors="replace")
    print(re.sub(r"(?m)^zdr:[0-9a-fA-F]+\s*\n?|[\x00-\x08\x0b-\x1f\x7f-\x9f]", "", out), end="")
    counts = re.findall(r"(?m)^zdr:((?: [a-z_]{1,20}=\d{1,9})+)\s*$", out)
    if name != "export" and not counts or done.returncode:
        sys.exit("The %s command exited with code %d, or didn't end with its counts. Tell Claude only its last line, with any "
                 "customer's name taken out." % (name, done.returncode))
    state["counts"][name] = " ".join(re.findall(r"(?<= )(?:rows|gain|lose)=\d+", "".join(counts[-1:])))
    return out


def export(state, args):
    key = secrets.token_bytes(32)  # without it, the export's output can't be read
    data = bytes.fromhex("".join(re.findall(r"(?m)^zdr:([0-9a-fA-F]+)\s*$", run(state, "export", key.hex().encode() + b"\n"))))
    if not data:
        sys.exit("The export printed no zdr: lines. If it runs in a container, give it standard input (docker exec -i).")
    pad = b"".join(hashlib.sha256(key + n.to_bytes(4, "big")).digest() for n in range(len(data) // 32 + 1))
    write(private("customers.csv"), (int.from_bytes(data, "big") ^ int.from_bytes(pad[:len(data)], "big")).to_bytes(len(data), "big"))
    rows = read_csv("customers.csv", CUSTOMERS)[1]
    state["nameless"] = sum(1 for r in rows if not r["legal_name"]) > len(rows) / 2
    print("Saved %s." % many(len(rows)))


def load(state, args):
    if not (state.get("match") or {}).get("recorded"):
        sys.exit("Run match and record first.")
    with open(private("results.csv"), "rb") as f:
        run(state, "load_write" if args else "load", f.read())
    if args:
        state["loaded"] = [key for key, r in state["results"].items() if r["eligible"] == "yes"]


def index_list(state):
    header, rows = read_csv("list.csv")
    if {"legal_name", "domains"} <= set(header):
        state["columns"] = ["legal_name", "domains"]
    if not set(state.get("columns") or [None]) <= set(header):
        print("Columns in the list (don't paste them into a chat):" + "".join("\n  %d %s" % (n + 1, ascii(c)) for n, c in enumerate(header)))
        picked = [typed("Number of the column with the %s: " % what) for what in ("legal name", "domain")]
        if not all(p.isdigit() and 0 < int(p) <= len(header) for p in picked) or picked[0] == picked[1]:
            sys.exit("Give two different numbers from that list.")
        state["columns"] = [header[int(p) - 1] for p in picked]
    by_domain, by_name = collections.defaultdict(list), collections.defaultdict(list)
    for row in rows:
        entry = tuple(row[c] for c in state["columns"])
        for domain in domains(entry[1]):
            by_domain[domain].append(entry)
        by_name[re.sub(FORMS, "", exact(entry[0]))].append(entry)
    by_name.pop("", None)
    return by_domain, by_name


def match(state, args):
    if not state.get("list"):
        sys.exit("Run get-list first.")
    customers, earlier, by_hand = read_csv("customers.csv", CUSTOMERS)[1], state["results"], args == ["--by-hand"]
    ids = [c["customer_id"] for c in customers]
    if not ids or "" in ids or len(set(ids)) < len(ids) or not all(an_id(c["profile_id"]) for c in customers if c["profile_id"]):
        sys.exit("customers.csv needs one row per customer, each with its own customer_id and at most one profile_id, in letters, digits, - or _.")
    if os.path.exists(private("names.csv")):
        lines = read_csv("names.csv", CUSTOMERS[:1] + CUSTOMERS[2:])[1]
        names = {unquoted(n["customer_id"]): n for n in lines}
        if len(names) < len(lines):
            sys.exit("names.csv repeats a customer_id.")
        names = {key: n for key, n in names.items() if n["legal_name"] or n["confirmed"]}
        customers = [dict(c, **{k: names.get(c["customer_id"], c)[k] for k in CUSTOMERS[2:]}) for c in customers]
        print("names.csv covers %d of %s." % (len(set(names) & set(ids)), many(len(ids))))
    by_domain, by_name = ({}, {}) if by_hand else index_list(state)
    rows = []
    for c in customers:
        own = domains(c["domain"])
        hits = by_domain.get(min(own), []) if len(own) == 1 else []
        same = [h for h in hits if exact(h[0]) == exact(c["legal_name"]) != ""]
        named = by_name.get(re.sub(FORMS, "", exact(c["legal_name"])), [])
        why = OWN_TOOL if by_hand else BOTH if same else OTHER_NAME if hits else NAME_ONLY if named else NONE
        found = (same or hits or named)[:3]
        rows.append(dict({k: c[k] for k in CUSTOMERS}, why=why, name_on_list=" | ".join(h[0] for h in found),
                         domain_on_list=" | ".join(h[1] for h in found)))
    rows += [dict(earlier[key], why=GONE, name_on_list="", domain_on_list="") for key in sorted(set(earlier) - set(ids))
             if earlier[key]["eligible"] == "yes"]
    companies = collections.Counter(r["name_on_list"] for r in rows if r["name_on_list"])
    profiles, tag = collections.Counter(r["profile_id"] for r in rows), secrets.token_hex(2)
    for r in rows:
        old = earlier.get(r["customer_id"], {})
        r["shared"] = bool(r["profile_id"]) and profiles[r["profile_id"]] > 1
        notes = [text for text, found in (("not confirmed as one legal entity", r["confirmed"].lower() != "yes"),
                                          ("several customers match this company", companies[r["name_on_list"]] > 1),
                                          ("shares its profile, so it can't be marked", r["shared"])) if found]
        r["ask"] = r["why"] == GONE or (r["why"] == NONE and old.get("basis") == "list")
        r["why"] = DROPPED if r["ask"] and r["why"] == NONE else r["why"]
        r["facts"] = [r[k] for k in ("why", "legal_name", "domain", "name_on_list", "domain_on_list")] + notes
        r["decision"], r["criteria"] = "yes" if r["why"] == BOTH and not notes else "", ""
        current = not by_hand or old.get("basis") == "criteria" or old.get("reference") == state["list"]["version"]
        if old.get("facts") == r["facts"] and current and not r["ask"]:
            r["decision"], r["criteria"] = old["decision"], old["criteria"]
        r["listed"] = by_hand and r["why"] != GONE or bool(r["name_on_list"] or r["domain_on_list"])
        r["why"] = "; ".join([r["why"]] + notes * r["listed"])
    rows.sort(key=lambda r: (not r["ask"], bool(r["decision"]), not r["listed"]))
    for number, r in enumerate(rows):
        r["row"] = "r%s-%d" % (tag, number + 1)
    write(private("review.csv"), csv_bytes(REVIEW, rows, True))
    state["match"] = {"rows": rows, "earlier": earlier, "by_hand": by_hand, "recorded": False}
    state["by_hand"] = by_hand
    print("Wrote review.csv.")


def review(can_keep):
    """Only review.csv is readable, and only while this waits."""
    print(wrap("Open %s in a spreadsheet on this machine (not an online one, and not an editor connected to Claude)." % private("review.csv")))
    print(wrap(re.sub(r"\n {12}", " ", "In the decision column write:\n"
          "  yes       the company on the list is the legal entity that has the agreement with you. A parent company's\n"
          "            match doesn't cover a related entity unless Anthropic confirmed it in writing\n"
          "  criteria  it meets criteria that Anthropic approved in writing. Name them in the criteria column\n"
          "  no        not eligible. An empty cell means the same" + bool(can_keep) * (
          "\n  keep      leave the last result as it is. With routing on, an eligible customer's requests then stay in the ZDR\n"
          "            workspace. A customer no longer on the list or in your export needs keep, no, or criteria. For one no\n"
          "            longer on the list, follow \"When there's a new version\" in the docs. As a precaution, if you haven't\n"
          "            served them with ZDR, or aren't sure, write no, or criteria if they meet approved criteria.\n"
          "            If you match with your own tool, keep works for any customer with a result")), rest=" " * 12))
    print(wrap("Empty rows come first. The script filled in the others, from your last decision or because the domain and legal "
               "name match and your export confirms them, so read those too."))
    typed("Save it as CSV UTF-8, then press Enter. To finish later, save it and press Ctrl-C: ", "review.csv")


def record(state, args):
    if not state.get("match"):
        sys.exit("Run match first.")
    review(any(r["ask"] for r in state["match"]["rows"]) or state["match"]["by_hand"] and state["match"]["earlier"])
    lines = read_csv("review.csv", REVIEW[:3])[1]
    given, rows, earlier, wrong, results = {r["row"]: r for r in lines}, state["match"]["rows"], state["match"]["earlier"], [], {}
    if set(given) - {r["row"] for r in rows} or not given or len(given) < len(lines):
        sys.exit("review.csv is from another match, or repeats a row. Use the newest one. To start over, run this script with match.")
    for r in rows:
        cells = given.get(r["row"], {"decision": "", "criteria": ""})
        decision, criteria = cells["decision"].lower(), cells["criteria"].lstrip("'")
        allowed = ["no"] + ["keep" if r["ask"] else ""] + ["yes"] * r["listed"] + ["criteria"] * bool(criteria)
        if state["match"]["by_hand"] and not r["ask"] and r["customer_id"] in earlier:
            allowed.append("keep")
        if decision not in allowed:
            wrong.append("%s (%s)" % (r["row"], " or ".join(filter(None, allowed))))
        elif decision == "keep":
            results[r["customer_id"]] = dict(earlier[r["customer_id"]], kept=True, why="kept", profile_id=r["profile_id"], shared=r["shared"])
        else:
            basis = {"yes": "list", "criteria": "criteria"}.get(decision, "")
            results[r["customer_id"]] = dict(
                r, decision=decision, criteria=criteria, basis=basis, eligible="yes" if basis else "no", kept=False,
                reference=criteria if basis == "criteria" else state["list"]["version"], decided_on=datetime.date.today().isoformat())
    if wrong:
        sys.exit("Nothing recorded. These rows need another decision (criteria also needs the criteria column):\n  " + "\n  ".join(wrong[:20]))
    lost = [key for key, r in results.items() if r["eligible"] == "no" and state["results"].get(key, {}).get("eligible") == "yes"]
    yes = [r for r in rows if results[r["customer_id"]]["eligible"] == "yes"]
    ask("This records %s as eligible (%d filled in by the script) and %d as not eligible.%s" % (
        many(len(yes)), sum(1 for r in yes if r["decision"]), len(rows) - len(yes), " %s will lose eligibility, so once you load this with "
        "routing on, their requests stop going through the ZDR workspace." % many(len(lost)) if lost else ""), "yes")
    write(private("results.csv"), csv_bytes(RESULTS, list(results.values())))
    write(private("record-%s.csv" % time.strftime("%Y%m%d-%H%M%S")), csv_bytes(RESULTS + CUSTOMERS[1:2] + REVIEW[1:4] + REVIEW[5:], list(results.values()), True))
    state["results"], state["match"]["recorded"] = results, True
    print("Wrote results.csv and a dated record. To change a decision, repeat step 3.")


def to_mark(state):
    return [r for r in state["results"].values() if r["basis"] == "list" and r["reference"] == state["list"]["version"]
            and r["profile_id"] and not (r["shared"] or r["kept"]) and state["marks"].get(r["profile_id"]) != ["marked", r["customer_id"]]]


def to_unmark(state):
    right = {(r["profile_id"], r["customer_id"]) for r in state["results"].values() if r["eligible"] == "yes" and not r["shared"]}
    again = {r["profile_id"] for r in to_mark(state) if state["list"]["api"]}
    return [(profile, customer) for profile, (_, customer) in sorted(state["marks"].items())
            if (profile, customer) not in right and profile not in again]


def update(state, api, profiles, value):
    """Sets or removes the mark on each profile, and saves after each one."""
    failed = collections.Counter()
    for number, (profile, customer) in enumerate(profiles):
        first = profile not in state["marks"]
        if value:
            state["marks"][profile] = ["sent", customer]  # a lost reply can still have marked it
            save(state)
        status, body = api.json("/" + profile, body={"policy_attestations": {api.policy: value}})
        shown = (body.get("policy_attestations") or {}).get(api.policy)
        done = (status == 200 and bool(shown) == bool(value)) or (status == 404 and not value)
        if done and value:
            state["marks"][profile][0] = "marked"
        elif done or status == 404 or (first and api.tries == 1 and status in (400, 401, 403)):
            state["marks"].pop(profile)
        save(state)
        if status in (400, 401, 403, 429):
            sys.exit("Stopped after %d of %d, because %s" % (number, len(profiles), problem(status)))
        if not done:
            failed[status] += 1
    print("Done: %d of %d." % (len(profiles) - sum(failed.values()), len(profiles)) + "".join(
        "\n  %s: %s" % (many(n, "profile"), problem(status)) for status, n in failed.items()))


def mark(state, args):
    if not (state.get("match") or {}).get("recorded"):
        sys.exit("Run match and record first.")
    if not state["list"]["api"]:
        sys.exit("This script marks only from a list downloaded with the API. Run get-list without a file, or mark by hand as the docs show.")
    chosen = to_mark(state)[:int(args[0]) if args else None]
    if not chosen:
        return print("No customer to mark. Eligible customers are already marked or can't be marked yet, for example because they have no user profile (/claude-api user-profiles adds them). "
                     "Mark customers who meet approved criteria by hand, as the docs show.")
    words = quote("mark each", whole=True)
    state["no_page"] = not words
    if not words:
        sys.exit("Marking is off, because the docs section that says what a mark means couldn't be read. Try again later.")
    api = Api(state)
    state["newest"] = api.newest()["id"]
    if state["newest"] != state["list"]["version"]:
        sys.exit("There's a newer version of the list. Repeat step 3 first.")
    source, *parts = words.strip().split("\n\n")
    opening = list(itertools.takewhile(lambda part: "`" not in part, parts))  # the API details start at the first paragraph with inline code
    said = lambda part: re.search(r"(?i)by marking|tell\w* Anthropic|attest\b|audit|records", part)
    statement = [part for part in parts if part in opening or said(part)] if any(map(said, parts)) else parts
    print(wrap("This marks %s as eligible on list version %s, at %s.\n" % (many(len(chosen)), state["list"]["version"], api.shown)))
    print(paint("The mark is your statement to Anthropic.", 1))
    print(wrap(source.rstrip(":") + ", which also has the API details:" * (statement != parts) + ":" * (statement == parts)))
    ask(wrap("\n\n".join(statement), "  | ", "  | "), "yes")
    update(state, api, [(r["profile_id"], r["customer_id"]) for r in chosen], {"type": "list", "eligibility_list_id": state["list"]["version"]})
    if any(state["marks"].get(r["profile_id"], [""])[0] == "marked" for r in chosen):
        print("Send each marked customer's user profile ID on their requests.")


def unmark(state, args):
    chosen = to_unmark(state)
    if not chosen:
        return print("No mark to remove.")
    api = Api(state)
    ask("%s\n%s to clear, because the customer is no longer eligible or the profile is now shared or replaced. First load your decisions (for a shared profile, write no "
        "for its customers), and make sure their requests no longer go through the ZDR workspace." % (quote("remove a mark", whole=True) or "Read the docs section on removing a mark first.", many(len(chosen), "marked profile")), "moved")
    ask("This removes %s at %s." % (many(len(chosen), "mark"), api.shown), "yes")
    update(state, api, chosen, None)


def show_docs(name):
    own = {"access": "check that access", "workspaces": "separate eligible"}.get(name)
    text = (own and quote(own) or quote("(?:set up|accept the terms)", "offer") or not own and quote("before you begin")
            or "The docs section for this step couldn't be read. It's linked from %s." % DOCS)
    print(wrap(re.sub(r"\*\*|`", "", re.sub(r"(?m)^( *)\* ", r"\1- ", text)).rstrip()))


def note(state, args):
    state["said"][args[0]] = datetime.date.today().isoformat()


def done(state, args):
    if args[0] != "deploy":
        show_docs(args[0])
    ask("This records, on this machine only, that %s." % SAID[args[0]], "yes")
    note(state, args)


def requirements(state):
    """Done only on what this script saw or the person typed."""
    said = lambda name, todo: "done, you said on " + state["said"][name] if name in state["said"] else todo + ", then type yes in the guide"
    return ["1. Terms: " + said("terms", "not confirmed. You accept them as checklist step 1 says"),
            "2. Deploy: " + said("deploy", "not confirmed. Your engineer does checklist step 2"),
            "3. Eligible customers: " + ("not started" if not state.get("list") else "in progress" if list_step(state)
                                         else "recorded and loaded for this list version"),
            "4. Workspaces: " + said("workspaces", "not confirmed. An organization admin creates them in the Console"),
            "5. Access to ZDR: " + said("access", "not confirmed. You confirm it as checklist step 5 says"),
            "6. Marks: " + ("%s without the user profile that a mark needs (checklist step 6)" % many(bare(state), "eligible customer")
                            if bare(state) else "see the counts below" if state["results"] else "not started"),
            "7. Routing: can't be seen from here. Finish checklist step 7, and check that traffic moved, before you tell a customer that ZDR applies", ""]


def bare(state):
    return sum(1 for r in state["results"].values() if r["eligible"] == "yes" and not r["profile_id"])


def status_text(state):
    """Claude reads this, so it must have no names."""
    held, matched, results = state.get("list"), state.get("match"), list(state["results"].values())
    count = lambda rows, test: sum(1 for r in rows if test(r))
    lines = requirements(state) + ["List: " + ("none yet" if not held else held["version"] if held["api"] else "a file from the account team")]
    if matched:
        rows = matched["rows"]
        lines.append("Matched against it: %s; " % many(len(rows)) + ("decisions recorded" if matched["recorded"] else (
            "decisions not recorded yet, %d left for you to review, %d no longer on the list or in your export" % (
                count(rows, lambda r: r["listed"] and not r["decision"]), count(rows, lambda r: r["ask"])))))
    if results:
        yes = [r for r in results if r["eligible"] == "yes"]
        lines.append("Last recorded: %d eligible by the list, %d by approved criteria, %d not eligible; of the eligible, %d have no "
                     "profile and %d are kept eligible" % (
                         count(yes, lambda r: r["basis"] == "list"), count(yes, lambda r: r["basis"] == "criteria"),
                         len(results) - len(yes), count(yes, lambda r: not r["profile_id"]), count(yes, lambda r: r["kept"])))
        lines.append("Marks: %d sent, %d of them unconfirmed; %d to mark, %d to remove; %d eligible with no mark" % (
            len(state["marks"]), count(state["marks"].values(), lambda m: m[0] != "marked"),
            len(to_mark(state)) if held["api"] else 0, len(to_unmark(state)), count(yes, lambda r: r["profile_id"] not in state["marks"])))
        lines += ["Don't tell a customer that ZDR applies until access is on and you've recorded that they're eligible, marked them, and moved their traffic."] * any(
            state["marks"].get(r["profile_id"]) != ["marked", r["customer_id"]] for r in yes)
        lines += ["Marking is off, because the docs section on it wasn't found. Run the guide to try again."] * bool(state.get("no_page") and held["api"] and to_mark(state))
        lines += ["This script marks only from a list downloaded with the API. Mark by hand with the file's version ID, as the docs show."] * (
            any(r["basis"] == "list" for r in yes) and not held["api"])
    lines += ["Last load: " + state["counts"]["load_write"]] if "load_write" in state["counts"] else []
    by_hand = count(results, lambda r: r["basis"] == "criteria")
    lines += ["To mark by hand with the policy value, as the docs show: %s eligible by approved criteria." % many(by_hand)] * bool(by_hand)
    kept = count(results, lambda r: r["kept"] and r["eligible"] == "yes")
    lines += ["For the account team, if the docs don't cover them: %s kept eligible. The newest record- file in the private folder "
              "shows who (run chmod 600 on it to open it)." % many(kept)] * bool(kept)
    number, _, words = next_step(state)
    return "\n".join(lines + ["Now: " + ("the checklist's Later part" if number == LATER else "step %d of 7, %s" % (number, STAGES[number - 1].lower())), "Next: " + words, "This script can't see routing, workspaces or scheduled runs.\n"])


def progress(state):
    """The progress page shows this and Claude can read it, so it must have no names."""
    results, said = list(state["results"].values()), state["said"]
    yes = [r for r in results if r["eligible"] == "yes"]
    unmarked = sum(1 for r in yes if state["marks"].get(r["profile_id"]) != ["marked", r["customer_id"]])
    notes = {number: "You said so on " + said[name] for number, name in ((1, "terms"), (2, "deploy"), (4, "workspaces"), (5, "access")) if name in said}
    if "load --write" in state["done"]:
        notes[3] = "Loaded earlier. A repeat is in progress" if list_step(state) else "Recorded and loaded for this list version"
    if yes and not unmarked and not to_unmark(state):
        notes[6] = "Each eligible customer is marked"
    ticked = sorted(notes)
    notes.setdefault(6, "%d eligible with no mark" % unmarked if unmarked else "")
    notes[7] = "Can't be seen from here"
    return {"now": next_step(state)[0], "done": ticked, "notes": notes, "at": time.strftime("%b %d, %H:%M"),
            "tiles": [[len(results), "reviewed"], [len(yes), "eligible"], [len(results) - len(yes), "not eligible"], [len(yes) - unmarked, "marked"]] * bool(results),
            "status": list(filter(None, status_text(state).splitlines()))}


def list_step(state):
    """The next step of the check against the list, as a command and words, or None once its results are loaded."""
    after = lambda name, *others: state["done"].get(name, 0) > max(state["done"].get(other, 0) for other in others)
    if not state.get("list"):
        return "get-list", "get Anthropic's list"
    if state["list"]["api"] and state.get("newest", state["list"]["version"]) != state["list"]["version"]:
        return "get-list", "get the newer version of the list (the checklist's Later part)"
    if not state.get("match") and not after("export", "get-list"):
        return "export", "export your customers, then match them"
    if not state.get("match") or after("export", "match"):
        return "match", "fill in legal names, then match your customers" if state.get("nameless") and not os.path.exists(private("names.csv")) else "match your customers"
    if not state["match"]["recorded"]:
        return "record", "review the matches in a spreadsheet"
    if not after("load --write", "record"):
        return ("load --write", "load your decisions") if after("load", "record") else ("load", "try your decisions as a dry run, then load them")
    return None


def repeat_at(state, number):
    """A repeat of the list steps or of marking shows at the step the person had reached, so the tracker doesn't move back."""
    return {6: 6, 7: LATER}.get(state.get("reached"), number)


def next_step(state, skip=()):
    """The checklist step, the command that the guide runs (None where it has none) and the words for the status."""
    step, said = list_step(state), state["said"]
    marking = bool(state.get("list") and state["list"]["api"] and to_mark(state) and not state.get("no_page") and "mark" not in skip)
    marker = "mark" if "mark 1" in skip or any(m[0] == "marked" for m in state["marks"].values()) else "mark 1"
    ready = all(name in said for name in ("terms", "workspaces", "access"))
    leaving = any(state["results"].get(key, {}).get("eligible") != "yes" for key in state.get("loaded", []))
    for name, number in (("terms", 1), ("deploy", 2)) * (not state.get("list")):
        if name not in said:
            return number, "done " + name, "finish checklist step %d, then type yes in the guide" % number
    if step and step[0].startswith("load") and marking and ready and not leaving:  # with routing on, a load moves traffic, so mark first
        return repeat_at(state, 6), marker, "mark, then %s. If marking fails, load anyway, and don't tell those customers that ZDR applies" % step[1]
    if step:
        return (repeat_at(state, 3),) + step
    if to_unmark(state):
        return LATER, "unmark", "confirm that the traffic of customers no longer eligible left the ZDR workspace, then remove their marks"
    if not any(r["eligible"] == "yes" for r in state["results"].values()):
        return LATER, None, "no customer is eligible on this list. Apply any criteria that Anthropic approved in writing, or go to the checklist's Later part on a new version"
    for name, number in (("terms", 1), ("deploy", 2), ("workspaces", 4)):
        if name not in said and "done " + name not in skip:
            return number, "done " + name, "finish checklist step %d, then type yes in the guide" % number
    if "access" not in said and "done access" not in skip:
        return 5, "done access", "confirm access as checklist step 5 says, then type yes in the guide" + ", then mark" * marking
    if marking:
        return repeat_at(state, 6), marker, "mark, then %s. If marking fails, follow what it prints" % REST
    if bare(state) and "profiles" not in skip:
        return repeat_at(state, 6), "profiles", "checklist step 6. If customers have profiles already, ask Claude to add their IDs to the export. Then " + REST
    if not ready:
        return 4 if "workspaces" not in said else 5, None, "Finish steps 4 and 5 before step 7."
    hand = any(r["eligible"] == "yes" and r["profile_id"] and (r["basis"] == "criteria" or not state["list"]["api"]) for r in state["results"].values())
    shared = any(r["eligible"] == "yes" and r["shared"] for r in state["results"].values())
    return 7, None, "give each eligible customer who shares a user profile their own, and repeat checklist step 3. Then " * shared + "mark by hand any customers you haven't yet (checklist step 6). Then " * hand + REST + ". Then " + FINISHED


def fill_names(state, args):
    """Adds a row to names.csv for each customer with no legal name, and waits while the person fills them in."""
    columns = CUSTOMERS[:1] + CUSTOMERS[2:]
    header, rows = read_csv("names.csv", columns) if os.path.exists(private("names.csv")) else (columns, [])
    known = {unquoted(r["customer_id"]): r for r in rows}
    filled = {key for key, r in known.items() if r["legal_name"] or r["confirmed"]}
    lacking = [c for c in read_csv("customers.csv", CUSTOMERS)[1] if not c["legal_name"] and c["customer_id"] not in filled]
    if not lacking:
        return
    new = [collections.defaultdict(str, customer_id=c["customer_id"], domain=c["domain"]) for c in lacking if c["customer_id"] not in known]
    if new:
        write(private("names.csv"), csv_bytes(header, rows + new, True))
    print(wrap("No legal name yet for %s. Open %s in a spreadsheet on this machine (not an online one, and not an editor connected to Claude). "
               "Keep customer_id as text. For each customer, fill in:" % (many(len(lacking)), private("names.csv"))))
    print(wrap("legal_name  the company's legal name\ndomain      its primary domain\nconfirmed   yes only if the row is one legal entity and both values come from your "
               "agreement or your own verification, otherwise no", "  ", " " * 14))
    typed("Save it as CSV UTF-8, then press Enter. To finish later, save it and press Ctrl-C: ", "names.csv")


def checklist():
    """The checklist's steps by number, each as a title, who does it and its points."""
    try:
        with open(os.path.join(PROJECT, "CHECKLIST.md"), encoding="utf-8", errors="replace") as f:
            text = re.sub(r"[^\n\x20-\x7e]", "?", f.read(1 << 18))
    except OSError:
        text = ""
    steps = {int(n[0]) if n[0].isdigit() else LATER: (title, who, re.findall(r"(?m)^   - (.*)", body)) for n, title, who, body in re.findall(
        r"(?m)^(\d\.|Later:) \*\*(.{1,200}?)\*\* \((.{1,50})\)\n((?:   - .*\n?)+)", text)}
    if sorted(steps) != list(range(1, 9)):
        sys.exit("zdr-eligibility/CHECKLIST.md is missing or from an earlier version. Run /claude-api customer-zdr-eligibility, and ask Claude to update it.")
    return steps


def show_step(state, steps, number):
    ticked = progress(state)["done"]
    signs = "\u25cf\u2713\u25cb" if sys.stdout.encoding.lower().startswith("utf") else ">+-"
    bar = [paint("%s %s" % (signs[0], name), 33) if n == number else paint("%s %s" % (signs[1], name), 32) if n in ticked else paint("%s %s" % (signs[2], name), 2)
           for n, name in enumerate(STAGES, 1)]
    title, who, points = steps[number]
    if number in DOCS_FIRST:  # above the tracker, so that the tracker and what to do stay on screen at the prompt
        print("\n%s\n%s\n" % (paint("-" * 40, 2), paint("What the docs say about step %d. What to do is below." % number, 1)))
        show_docs(DOCS_FIRST[number])
    print("\n%s\n%s\n\n%s\n" % (paint("-" * 40, 2), ("  " if shutil.get_terminal_size().columns > 72 else "\n").join(bar), paint(
        wrap("%s: %s (%s)" % ("Later" if number == LATER else "Step %d of 7" % number, title, who)), 1)))
    print("\n".join(wrap(point, "  - ", "    ") for point in points))


def choose(text, *words):
    """Takes pairs of a word and what it does. Returns the word the person typed, or exits on an empty line."""
    print("\n" + wrap(text))
    for word, what in words:
        print(wrap(what, "  %-7s" % word, " " * 9))
    while True:
        answer = input("Type %s, or press Enter to stop here: " % ", ".join(word for word, _ in words)).strip().lower()
        if not answer:
            sys.exit(0)
        if answer in dict(words):
            return answer


def guide():
    """Reads the state before each step, because a command run in another terminal can change it."""
    steps, skip, queue, shown, last = checklist(), set(), [], None, None
    page = pathlib.Path(PROJECT, "progress.html").absolute()
    print(wrap("This walks you through the steps to offer ZDR to your customers. It asks before it downloads the list, runs your application's commands or changes a mark. "
               "You can stop at any prompt, and run it again to pick up where you stopped."))
    print("Progress page: " + page.as_uri() if page.is_file() else "For the progress page, run /claude-api customer-zdr-eligibility in this project.")
    session(lambda state, _: state.pop("no_page", None))
    while True:
        state = session(lambda *_: None)
        number, command, words = next_step(state, skip)
        number, command = (repeat_at(state, 3), queue.pop(0)) if queue else (number, command)
        if number != shown:
            show_step(state, steps, number)
        if state.get("reached", 0) < number < LATER:
            session(lambda state, _: state.update(reached=number))
        shown, unfinished, last = number, command and command == last, None
        if unfinished and not command.startswith("mark"):
            sys.exit("That step didn't finish, so the guide stopped. Check the lines above.")
        elif unfinished:
            answer = choose("Marking didn't finish.", ("again", "try again"), *[("all", "try every eligible customer who has no mark")] * (command == "mark 1"),
                            ("skip", "go on without it for now"))
            skip |= {"all": {"mark 1"}, "skip": {"mark"}}.get(answer, set())
        elif command is None and number < 7:
            choose(words, ("again", "go back to them now"))
            skip, shown = set(), None
        elif command is None:
            choose("Your engineer does this step, and this script can't see it. " * (number == 7) + "Next: %s." % words,
                   ("again", "check for a new list version or new customers now"))
            queue, skip = ["get-list", "export"], set()
        elif command.startswith("done "):
            name = command[5:]
            answer = choose("Typing yes records, on this machine only, that %s." % SAID[name], ("yes", "it's done"),
                            *[("later", "go on, and come back to this")] * (number > 2))
            if answer == "yes":
                session(note, [name])
            else:
                skip.add(command)
        elif command == "profiles":
            if choose("No user profile yet for %s, so they can't be marked." % many(bare(state), "eligible customer"), (
                    "again", "export and match again, once the export has their profile IDs"), ("later", "go on, and come back to this")) == "again":
                queue = ["get-list", "export"]
            else:
                skip.add(command)
        elif command == "get-list":
            answer = choose("Get Anthropic's eligibility list.", ("yes", "download the newest version from Anthropic's API, with ANTHROPIC_API_KEY or your ant sign-in"),
                            ("file", "use a file from your account team"), *[("same", "keep the list you have")] * bool(queue))
            if answer == "file":
                path = input("Path of the file: ").strip()  # a file dragged into a terminal arrives quoted or with backslashes
                path = path.strip("'\"") if os.name != "posix" or path[:1] in "'\"" else re.sub(r"\\(.)", r"\1", path)
                session(get_list, [os.path.expanduser(path)], command)
            elif answer == "yes":
                session(get_list, [], command)
        else:
            print("\n" + paint("Next: " + NEXT[command], 1))
            verb, *args = command.split(" ")
            if verb == "match":
                session(fill_names)
                by_hand = state["by_hand"] if "by_hand" in state else choose("Choose how to match. Matching runs on this machine.", ("yes", "let this script match them"), (
                    "own", "decide each one yourself, with your own tool or your account team's matching script")) == "own"
                args = ["--by-hand"] * by_hand
            last = command
            try:
                session(COMMANDS[verb], args, command)
            except SystemExit as e:
                if verb != "mark":
                    raise
                print(e.code)


def lock(mode, but=""):
    """Between runs, files with names have no read permission, so that a search of the home folder doesn't print them (POSIX only)."""
    for name in os.listdir(PRIVATE) if os.name == "posix" else []:
        if name != "eligibility.py" and os.path.isfile(private(name)) and not os.path.islink(private(name)):
            os.chmod(private(name), 0o600 if name == but else mode)


def by_a_person():
    return sys.stdin.isatty() and sys.stdout.isatty() and "CLAUDE_CODE_CHILD_SESSION" not in os.environ


COMMANDS = {"get-list": get_list, "export": export, "match": match, "record": record, "load": load, "mark": mark, "unmark": unmark, "done": done}
NEXT = {"export": "export your customers", "match": "match them against the list", "record": "review the matches", "load": "try your decisions as a dry run",
        "load --write": "load your decisions", "mark 1": "mark one customer, to try it", "mark": "mark the eligible customers who have no mark yet", "unmark": "remove marks"}


def session(command, args=(), name=""):
    """Runs one command with the files unlocked, then saves, locks them and writes the status. Returns the state."""
    held = os.open(PRIVATE, os.O_RDONLY) if fcntl else None
    try:
        if fcntl:
            fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)  # a second run would save over this one's marks
    except BlockingIOError:
        sys.exit("This script is running in another terminal. Finish or stop it there first.")
    lock(0o600)
    state = {"results": {}, "marks": {}, "counts": {}, "done": {}, "said": {}}
    try:
        with open(private("state.json"), encoding="utf-8") as f:
            state.update(json.load(f))
    except (OSError, ValueError):
        if any(os.path.exists(private(name)) for name in ("state.json", "list.csv", "results.csv")):
            lock(0)
            sys.exit("%s is missing or damaged. It records whom you marked. Restore it, or move the folder away, run "
                     "/claude-api customer-zdr-eligibility to get the script back, and read earlier marks from each user profile, as the docs show." % private("state.json"))
    before = json.dumps(state)
    try:
        command(state, args)
        if name:
            state["done"][name if name.startswith("load") else name.split(" ")[0]] = max(state["done"].values(), default=0) + 1
    finally:
        try:
            if json.dumps(state) != before:
                save(state)
        finally:
            lock(0)
            if fcntl:
                os.close(held)
        write(os.path.join(PROJECT, "status.txt"), status_text(state).encode())
        session.last = state
        with contextlib.suppress(OSError):  # on Windows, the browser can have it open
            write(os.path.join(PROJECT, "status.js"), ("progress(%s)\n" % json.dumps(progress(state))).encode())
    return state


session.last = None


def main(args):
    extra = {"get-list": r".+", "match": "--by-hand", "load": "--write", "mark": r"[1-9]\d*", "done": "|".join(SAID)}.get(args[0] if args else "", "$^")
    if not args or args[0] not in list(COMMANDS) + ["guide"] or len(args) > 2 or args == ["done"] or not all(re.fullmatch(extra, a) for a in args[1:]):
        sys.exit(__doc__)
    if not by_a_person():
        sys.exit("Not run, because this handles customer names. Run it in your own terminal, with no pipe or redirect, and not in "
                 "Claude Code (or with ! there).")
    if not os.path.isdir(PROJECT):
        sys.exit("Run it from the project's root folder, which has the %s folder." % PROJECT)
    real = os.path.realpath(PRIVATE)
    if real != os.path.join(os.path.realpath(os.path.dirname(PRIVATE)), os.path.basename(PRIVATE)) or (real + os.sep).startswith(
            os.path.realpath(".").rstrip(os.sep) + os.sep):
        sys.exit("%s must be a folder outside the project, not a link." % PRIVATE)
    sys.excepthook = lambda kind, _, tb: print("Stopped by %s at line %d of this script." % (  # an error's text could hold a name
        kind.__name__, [line for frame, line in traceback.walk_tb(tb) if frame.f_globals is globals()][-1]), file=sys.stderr)
    sys.stdout.reconfigure(errors="backslashreplace")
    os.makedirs(PRIVATE, 0o700, exist_ok=True)
    os.chmod(PRIVATE, 0o700)
    for name in {"SIGHUP", "SIGTERM"} & set(dir(signal)):  # a closed terminal must still lock the files
        signal.signal(getattr(signal, name), signal.default_int_handler)
    try:
        guide() if args == ["guide"] else session(COMMANDS[args[0]], args[1:], " ".join(args))
    except (KeyboardInterrupt, EOFError):
        sys.exit("\nStopped.")
    finally:
        if session.last:
            print(wrap("\n" + status_text(session.last) + "To pick up here, run guide again.\n" * (args == ["guide"])), end="")


if __name__ == "__main__":
    main(sys.argv[1:])
