use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

use super::{Runtime, ToolOutput};

const MAX_NAME: usize = 64;

pub const ADJECTIVES: &[&str] = &[
    "abundant", "ancient", "bright", "calm", "cheerful", "clever", "cozy", "curious", "dapper",
    "dazzling", "deep", "delightful", "eager", "elegant", "enchanted", "fancy", "fluffy",
    "gentle", "gleaming", "golden", "graceful", "happy", "hidden", "humble", "jolly", "joyful",
    "keen", "kind", "lively", "lovely", "lucky", "luminous", "magical", "majestic", "mellow",
    "merry", "mighty", "misty", "noble", "peaceful", "playful", "polished", "precious", "proud",
    "quiet", "quirky", "radiant", "rosy", "serene", "shiny", "silly", "sleepy", "smooth",
    "snazzy", "snug", "snuggly", "soft", "sparkling", "spicy", "splendid", "sprightly",
    "starry", "steady", "sunny", "swift", "tender", "tidy", "toasty", "tranquil", "twinkly",
    "valiant", "vast", "velvet", "vivid", "warm", "whimsical", "wild", "wise", "witty",
    "wondrous", "zany", "zesty", "zippy", "breezy", "bubbly", "buzzing", "cheeky", "cosmic",
    "cozy", "crispy", "crystalline", "cuddly", "drifting", "dreamy", "effervescent", "ethereal",
    "fizzy", "flickering", "floating", "floofy", "fluttering", "foamy", "frolicking", "fuzzy",
    "giggly", "glimmering", "glistening", "glittery", "glowing", "goofy", "groovy", "harmonic",
    "hazy", "humming", "iridescent", "jaunty", "jazzy", "jiggly", "melodic", "moonlit", "mossy",
    "nifty", "peppy", "prancy", "purrfect", "purring", "quizzical", "rippling", "rustling",
    "shimmering", "shimmying", "snappy", "snoopy", "squishy", "swirling", "ticklish", "tingly",
    "twinkling", "velvety", "wiggly", "wobbly", "woolly", "zazzy", "abstract", "adaptive",
    "agile", "async", "atomic", "binary", "cached", "compiled", "composed", "compressed",
    "concurrent", "cryptic", "curried", "declarative", "delegated", "distributed", "dynamic",
    "eager", "elegant", "encapsulated", "enumerated", "eventual", "expressive", "federated",
    "functional", "generic", "greedy", "hashed", "idempotent", "immutable", "imperative",
    "indexed", "inherited", "iterative", "lazy", "lexical", "linear", "linked", "logical",
    "memoized", "modular", "mutable", "nested", "optimized", "parallel", "parsed",
    "partitioned", "piped", "polymorphic", "pure", "reactive", "recursive", "refactored",
    "reflective", "replicated", "resilient", "robust", "scalable", "sequential", "serialized",
    "sharded", "sorted", "staged", "stateful", "stateless", "streamed", "structured",
    "synchronous", "synthetic", "temporal", "transient", "typed", "unified", "validated",
    "vectorized", "virtual",
];

pub const GERUNDS: &[&str] = &[
    "aurora", "avalanche", "blossom", "breeze", "brook", "bubble", "canyon", "cascade", "cloud",
    "clover", "comet", "coral", "cosmos", "creek", "crescent", "crystal", "dawn", "dewdrop",
    "dusk", "eclipse", "ember", "feather", "fern", "firefly", "flame", "flurry", "fog",
    "forest", "frost", "galaxy", "garden", "glacier", "glade", "grove", "harbor", "horizon",
    "island", "lagoon", "lake", "leaf", "lightning", "meadow", "meteor", "mist", "moon",
    "moonbeam", "mountain", "nebula", "nova", "ocean", "orbit", "pebble", "petal", "pine",
    "planet", "pond", "puddle", "quasar", "rain", "rainbow", "reef", "ripple", "river", "shore",
    "sky", "snowflake", "spark", "spring", "star", "stardust", "starlight", "storm", "stream",
    "summit", "sun", "sunbeam", "sunrise", "sunset", "thunder", "tide", "twilight", "valley",
    "volcano", "waterfall", "wave", "willow", "wind", "alpaca", "axolotl", "badger", "bear",
    "beaver", "bee", "bird", "bumblebee", "bunny", "cat", "chipmunk", "crab", "crane", "deer",
    "dolphin", "dove", "dragon", "dragonfly", "duckling", "eagle", "elephant", "falcon",
    "finch", "flamingo", "fox", "frog", "giraffe", "goose", "hamster", "hare", "heron", "hippo",
    "hummingbird", "jellyfish", "kitten", "koala", "ladybug", "lark", "lemur", "llama",
    "lobster", "lynx", "magpie", "meerkat", "moth", "nautilus", "newt", "octopus", "otter",
    "owl", "panda", "parrot", "peacock", "pelican", "penguin", "phoenix", "piglet", "platypus",
    "pony", "possum", "puffin", "puppy", "quail", "quokka", "rabbit", "raccoon", "raven",
    "robin", "salamander", "seahorse", "seal", "sloth", "snail", "sparrow", "sphinx", "squid",
    "squirrel", "starfish", "swan", "tiger", "toucan", "turtle", "unicorn", "walrus", "whale",
    "wolf", "wombat", "wren", "yeti", "zebra", "acorn", "anchor", "balloon", "beacon",
    "biscuit", "blanket", "bonbon", "book", "boot", "cake", "candle", "candy", "castle",
    "charm", "clock", "cocoa", "cookie", "crayon", "crown", "cupcake", "donut", "dream",
    "fairy", "fiddle", "flask", "flute", "fountain", "gadget", "gem", "gizmo", "globe",
    "goblet", "hammock", "harp", "haven", "hearth", "honey", "journal", "kazoo", "kettle",
    "key", "kite", "lantern", "lemon", "lighthouse", "locket", "lollipop", "mango", "map",
    "marble", "marshmallow", "melody", "mitten", "mochi", "muffin", "music", "nest", "noodle",
    "oasis", "origami", "pancake", "parasol", "peach", "pearl", "pebble", "pie", "pillow",
    "pinwheel", "pixel", "pizza", "plum", "popcorn", "pretzel", "prism", "pudding", "pumpkin",
    "puzzle", "quiche", "quill", "quilt", "riddle", "rocket", "rose", "scone", "scroll",
    "shell", "sketch", "snowglobe", "sonnet", "sparkle", "spindle", "sprout", "sundae", "swing",
    "taco", "teacup", "teapot", "thimble", "toast", "token", "tome", "tower", "treasure",
    "treehouse", "trinket", "truffle", "tulip", "umbrella", "waffle", "wand", "whisper",
    "whistle", "widget", "wreath", "zephyr", "abelson", "adleman", "aho", "allen", "babbage",
    "bachman", "backus", "barto", "bengio", "bentley", "blum", "boole", "brooks", "catmull",
    "cerf", "cherny", "church", "clarke", "cocke", "codd", "conway", "cook", "corbato", "cray",
    "curry", "dahl", "diffie", "dijkstra", "dongarra", "eich", "emerson", "engelbart",
    "feigenbaum", "floyd", "gosling", "graham", "gray", "hamming", "hanrahan", "hartmanis",
    "hejlsberg", "hellman", "hennessy", "hickey", "hinton", "hoare", "hollerith", "hopcroft",
    "hopper", "iverson", "kahan", "kahn", "karp", "kay", "kernighan", "knuth", "kurzweil",
    "lamport", "lampson", "lecun", "lerdorf", "liskov", "lovelace", "matsumoto", "mccarthy",
    "metcalfe", "micali", "milner", "minsky", "moler", "moore", "naur", "neumann", "newell",
    "nygaard", "papert", "parnas", "pascal", "patterson", "pearl", "perlis", "pike", "pnueli",
    "rabin", "reddy", "ritchie", "rivest", "rossum", "russell", "scott", "sedgewick", "shamir",
    "shannon", "sifakis", "simon", "stallman", "stearns", "steele", "stonebraker", "stroustrup",
    "sutherland", "sutton", "tarjan", "thacker", "thompson", "torvalds", "turing", "ullman",
    "valiant", "wadler", "wall", "wigderson", "wilkes", "wilkinson", "wirth", "wozniak", "yao",
];

pub const NOUNS: &[&str] = &[
    "baking", "beaming", "booping", "bouncing", "brewing", "bubbling", "chasing", "churning",
    "coalescing", "conjuring", "cooking", "crafting", "crunching", "cuddling", "dancing",
    "dazzling", "discovering", "doodling", "dreaming", "drifting", "enchanting", "exploring",
    "finding", "floating", "fluttering", "foraging", "forging", "frolicking", "gathering",
    "giggling", "gliding", "greeting", "growing", "hatching", "herding", "honking", "hopping",
    "hugging", "humming", "imagining", "inventing", "jingling", "juggling", "jumping",
    "kindling", "knitting", "launching", "leaping", "mapping", "marinating", "meandering",
    "mixing", "moseying", "munching", "napping", "nibbling", "noodling", "orbiting", "painting",
    "percolating", "petting", "plotting", "pondering", "popping", "prancing", "purring",
    "puzzling", "questing", "riding", "roaming", "rolling", "sauteeing", "scribbling",
    "seeking", "shimmying", "singing", "skipping", "sleeping", "snacking", "sniffing",
    "snuggling", "soaring", "sparking", "spinning", "splashing", "sprouting", "squishing",
    "stargazing", "stirring", "strolling", "swimming", "swinging", "tickling", "tinkering",
    "toasting", "tumbling", "twirling", "waddling", "wandering", "watching", "weaving",
    "whistling", "wibbling", "wiggling", "wishing", "wobbling", "wondering", "yawning",
    "zooming",
];

const NO_OP: &str = "No-op: there is no active EnterWorktree session to exit. This tool only operates on worktrees created by EnterWorktree in the current session — it will not touch worktrees created manually or in a previous session. No filesystem changes were made.";

#[derive(Debug, Clone)]
pub struct WorktreeSession {
    pub original_cwd: PathBuf,
    pub pre_enter_original_cwd: PathBuf,
    pub worktree_path: PathBuf,
    pub worktree_name: String,
    pub worktree_branch: String,
    pub original_branch: Option<String>,
    pub original_head_commit: Option<String>,
    pub entered_existing: bool,
    pub hook_based: bool,
    pub session_id: String,
}

impl WorktreeSession {
    pub fn from_json(value: &Value) -> Option<WorktreeSession> {
        let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
        let original_cwd = text("originalCwd")?;
        Some(WorktreeSession {
            original_cwd: PathBuf::from(original_cwd.clone()),
            pre_enter_original_cwd: PathBuf::from(
                text("preEnterOriginalCwd").unwrap_or(original_cwd),
            ),
            worktree_path: PathBuf::from(text("worktreePath")?),
            worktree_name: text("worktreeName").unwrap_or_default(),
            worktree_branch: text("worktreeBranch").unwrap_or_default(),
            original_branch: text("originalBranch"),
            original_head_commit: text("originalHeadCommit"),
            entered_existing: value
                .get("enteredExisting")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            hook_based: value.get("hookBased").and_then(Value::as_bool).unwrap_or(false),
            session_id: text("sessionId").unwrap_or_default(),
        })
    }

    pub fn json(&self) -> Value {
        let mut out = Map::new();
        let path = |value: &Path| json!(value.display().to_string());
        out.insert("originalCwd".into(), path(&self.original_cwd));
        out.insert("preEnterOriginalCwd".into(), path(&self.pre_enter_original_cwd));
        out.insert("worktreePath".into(), path(&self.worktree_path));
        out.insert("worktreeName".into(), json!(self.worktree_name));
        if !self.hook_based {
            out.insert("worktreeBranch".into(), json!(self.worktree_branch));
        }
        if let Some(branch) = &self.original_branch {
            out.insert("originalBranch".into(), json!(branch));
        }
        if let Some(head) = &self.original_head_commit {
            out.insert("originalHeadCommit".into(), json!(head));
        }
        out.insert("sessionId".into(), json!(self.session_id));
        if self.entered_existing {
            out.insert("enteredExisting".into(), json!(true));
        }
        if self.hook_based {
            out.insert("hookBased".into(), json!(true));
        }
        Value::Object(out)
    }
}

#[derive(Debug, Clone)]
pub struct PendingEnv {
    pub attachment: Value,
    pub text: String,
}

fn quote(value: &str) -> String {
    format!("\u{201c}{value}\u{201d}")
}

fn bounded_git(command: &mut Command, timeout: std::time::Duration) -> std::io::Result<std::process::Output> {
    let run = crate::plugin_market::git_env::run_with_timeout(crate::sandbox::helper_env::launch(command), Some(timeout))?;
    if run.timed_out {
        return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "git timed out"));
    }
    Ok(run.output)
}

pub(crate) fn git_output(command: &mut Command) -> std::io::Result<std::process::Output> {
    bounded_git(command, std::time::Duration::from_secs(30))
}

pub(crate) fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let output = git_output(crate::platform::command("git")
        .arg("-C")
        .arg(cwd)
        .args(args))
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn toplevel(cwd: &Path) -> Option<PathBuf> {
    git(cwd, &["rev-parse", "--show-toplevel"])
        .ok()
        .filter(|out| !out.is_empty())
        .map(PathBuf::from)
}

pub(crate) fn root_of(dir: &Path) -> Option<PathBuf> {
    toplevel(dir).map(|root| crate::platform::canonicalize(&root).unwrap_or(root))
}
pub(crate) fn create_agent_worktree(cwd: &Path, name: &str) -> anyhow::Result<PathBuf> {
    let root_output = git_output(agent_git(cwd).args(["rev-parse", "--show-toplevel"]))?;
    anyhow::ensure!(root_output.status.success(), "Cannot create isolated worktree: {}", String::from_utf8_lossy(&root_output.stderr).trim());
    let root = crate::platform::canonicalize(String::from_utf8_lossy(&root_output.stdout).trim())?;
    let parent = root.join(".claude").join("worktrees");
    std::fs::create_dir_all(&parent)?;
    let parent = crate::platform::canonicalize(parent)?;
    anyhow::ensure!(parent.starts_with(&root), "Worktree directory is outside the repository");
    anyhow::ensure!(
        !name.is_empty() && !name.starts_with('-') && name.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')),
        "Invalid worktree identifier"
    );
    let path = parent.join(name);
    anyhow::ensure!(!path.exists(), "Worktree path already exists: {}", path.display());
    let filters = git_output(agent_git(&root).args(["config", "--null", "--name-only", "--get-regexp", r"^filter\..*\.(smudge|process|required)$"]))?;
    anyhow::ensure!(filters.status.success() || filters.status.code() == Some(1), "Cannot inspect Git filters: {}", String::from_utf8_lossy(&filters.stderr).trim());
    let mut create = agent_git(&root);
    for key in filters.stdout.split(|byte| *byte == 0).filter(|key| !key.is_empty()) {
        let key = std::str::from_utf8(key)?;
        let value = if key.ends_with(".required") { "false" } else { "" };
        create.arg("-c").arg(format!("{key}={value}"));
    }
    let branch = format!("worktree-{name}");
    let lazy = crate::worktree_launch::lazy_fetch(&root, None);
    lazy.apply(&mut create);
    let head = git_output(agent_git(&root).args(["rev-parse", "HEAD"])).ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    let prefetch_failure = if head.is_empty() { None } else { lazy.prefetch(&root, &head, crate::worktree_launch::PREFETCH_MINUTES) };
    let output = git_output(create.args(["worktree", "add", "-b", &branch]).arg(&path).arg("HEAD"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let hint = match prefetch_failure {
            Some(failure) => format!("\n{failure}"),
            None if lazy.in_force => lazy.hint(&stderr, &head),
            None => String::new(),
        };
        anyhow::bail!("Cannot create isolated worktree at {}: {stderr}{hint}", path.display());
    }
    Ok(path)
}

fn agent_git(cwd: &Path) -> Command {
    let mut command = crate::platform::command("git");
    for (key, value) in crate::runtime_env::vars_os() {
        if key == "PATH" {
            command.env("PATH", crate::plugin_market::git_env::absolute_path(&value.to_string_lossy()));
        } else if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    command.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("-C").arg(cwd)
        .args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false",
            "-c", "core.attributesFile=/dev/null", "-c", "submodule.recurse=false"]);
    command
}

pub(crate) fn remove_agent_worktree_if_unchanged(path: &Path) -> anyhow::Result<bool> {
    if !holds_no_connector_downloads(path) || crate::tools::bash::running_shell_in(path).is_some() {
        return Ok(false);
    }
    let status = git_output(agent_git(path).args(["status", "--porcelain", "--untracked-files=all"]))?;
    anyhow::ensure!(status.status.success(), "cannot read its status: {}", String::from_utf8_lossy(&status.stderr).trim());
    if !status.stdout.is_empty() {
        return Ok(false);
    }
    let branch = git_output(agent_git(path).args(["rev-parse", "--abbrev-ref", "HEAD"]))?;
    anyhow::ensure!(branch.status.success(), "cannot read its branch");
    let branch = String::from_utf8_lossy(&branch.stdout).trim().to_string();
    let common = git_output(agent_git(path).args(["rev-parse", "--path-format=absolute", "--git-common-dir"]))?;
    anyhow::ensure!(common.status.success(), "cannot find its repository");
    let common = PathBuf::from(String::from_utf8_lossy(&common.stdout).trim());
    let root = common.parent().map(Path::to_path_buf).ok_or_else(|| anyhow::anyhow!("cannot find its repository"))?;
    // The commits only this branch holds: none, when every commit on it is
    // reachable from another branch.
    let unique = git_output(agent_git(&root)
        .args(["for-each-ref", "--format=%(refname)", "refs/heads/"]))?;
    anyhow::ensure!(unique.status.success(), "cannot list branches");
    let others: Vec<String> = String::from_utf8_lossy(&unique.stdout)
        .lines()
        .filter(|reference| *reference != format!("refs/heads/{branch}"))
        .map(str::to_string)
        .collect();
    let mut count = agent_git(path);
    count.args(["rev-list", "--count", "HEAD"]);
    if !others.is_empty() {
        count.arg("--not").args(&others);
    }
    let count = git_output(&mut count)?;
    anyhow::ensure!(count.status.success(), "cannot count its commits");
    if String::from_utf8_lossy(&count.stdout).trim() != "0" {
        return Ok(false);
    }
    let removed = git_output(agent_git(&root).args(["worktree", "remove"]).arg(path))?;
    anyhow::ensure!(removed.status.success(), "{}", String::from_utf8_lossy(&removed.stderr).trim());
    if branch != "HEAD" {
        let _ = git_output(agent_git(&root).args(["branch", "-D", &branch]));
    }
    Ok(true)
}

fn current_branch(cwd: &Path) -> Option<String> {
    git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])
        .ok()
        .filter(|out| !out.is_empty() && out != "HEAD")
}

fn head_commit(cwd: &Path) -> Option<String> {
    git(cwd, &["rev-parse", "HEAD"]).ok().filter(|out| !out.is_empty())
}

fn random_word(list: &'static [&'static str]) -> &'static str {
    use std::io::Read;
    let mut bytes = [0u8; 4];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok();
    let value = if filled {
        u32::from_be_bytes(bytes) as usize
    } else {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as usize)
            .unwrap_or(0);
        nanos.wrapping_mul(2654435761)
    };
    list[value % list.len()]
}

pub fn generate_name() -> String {
    format!(
        "{}-{}-{}",
        random_word(ADJECTIVES),
        random_word(GERUNDS),
        random_word(NOUNS)
    )
}

pub fn short_word_slug() -> String {
    format!("{}-{}", random_word(ADJECTIVES), random_word(GERUNDS))
}

pub(crate) fn name_error(name: &str) -> Option<String> {
    let length = name.encode_utf16().count();
    if length > MAX_NAME {
        return Some(format!("Invalid worktree name: must be {MAX_NAME} characters or fewer (got {length})"));
    }
    for segment in name.split('/') {
        if segment == "." || segment == ".." {
            return Some(format!("Invalid worktree name \"{name}\": must not contain \".\" or \"..\" path segments"));
        }
        if segment.to_lowercase().trim_end_matches('.') == ".git" {
            return Some(format!("Invalid worktree name \"{name}\": \"{segment}\" is a reserved git directory name"));
        }
        if segment.is_empty() || !segment.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
            return Some(format!(
                "Invalid worktree name \"{name}\": each \"/\"-separated segment must be non-empty and contain only letters, digits, dots, underscores, and dashes"
            ));
        }
    }
    if let Some(segment) = crate::permissions::sensitive_paths::protected_worktree_segment(name) {
        return Some(format!(
            "Invalid worktree name \"{name}\": \"{segment}\" is the name of a protected config folder. Choose another name. To reopen an existing worktree with this name, start Claude Code in that worktree's folder."
        ));
    }
    if name.split('/').any(|segment| segment.to_ascii_lowercase().trim_end_matches('.') == "connector-downloads")
        && crate::config::growthbook_feature("bot_protected_tengu_elegant_truffle") != Some(Value::Bool(false))
    {
        return Some(format!(
            "Invalid worktree name \"{name}\": Claude Code keeps this name for its downloads folder. Choose another name. To reopen an existing worktree with this name, start Claude Code in that worktree's folder."
        ));
    }
    None
}

fn schema_error(tool: &str, issues: Value) -> ToolOutput {
    let schema = super::deferred_defs()
        .into_iter()
        .find(|def| def.name == tool)
        .and_then(|def| serde_json::to_string(&def.input_schema).ok())
        .unwrap_or_default();
    let issues = serde_json::to_string_pretty(&issues).unwrap_or_default();
    let content = format!(
        "<tool_use_error>InputValidationError: {issues}\n\nThis tool's schema was not sent to the API — it was not in the discovered-tool set derived from message history. Without the schema in your prompt, typed parameters (arrays, numbers, booleans) get emitted as strings and the client-side parser rejects them. Load the tool first: call ToolSearch with query \"select:{tool}\", then retry this call. For reference, this tool's input schema is: {schema}</tool_use_error>"
    );
    ToolOutput {
        content: content.clone(),
        is_error: true,
        summary: None,
        loaded_tools: Vec::new(),
        blocks: Some(Value::String(content)),
        result: Some(json!(format!("InputValidationError: {issues}"))),
        launch: None,
            aux_cost: 0.0,
            thrown: None,
    }
}

pub fn plain_error(message: String) -> ToolOutput {
    ToolOutput {
        content: message.clone(),
        is_error: true,
        summary: None,
        loaded_tools: Vec::new(),
        blocks: Some(Value::String(message.clone())),
        result: Some(json!(format!("Error: {message}"))),
        launch: None,
            aux_cost: 0.0,
            thrown: None,
    }
}

fn text(input: &Value, key: &str) -> Option<String> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|value| !value.is_empty())
}

pub async fn enter(rt: &Runtime, input: &Value) -> ToolOutput {
    let conversation_id = match rt.current_conversation_id() {
        Ok(id) => id,
        Err(error) => return ToolOutput::err(error.to_string()),
    };
    let name = text(input, "name");
    let path = text(input, "path");
    if name.is_some() && path.is_some() {
        return schema_error(
            "EnterWorktree",
            json!([{
                "code": "custom",
                "path": [],
                "message": "Provide at most one of `name` or `path`, not both.",
            }]),
        );
    }
    if let Some(name) = &name {
        if let Some(message) = name_error(name) {
            return schema_error(
                "EnterWorktree",
                json!([{ "code": "custom", "message": message, "path": ["name"] }]),
            );
        }
    }
    if let Some(path) = path {
        return enter_existing(rt, &path, &conversation_id);
    }
    if rt.worktree_session().is_some() {
        return ToolOutput::err(
            "Already in a worktree session. Pass `path` to switch into another existing worktree, or use ExitWorktree to leave this one before creating a new worktree.",
        );
    }
    create(rt, name, &conversation_id).await
}

fn locked_by_live_session(reason: &str) -> bool {
    static FORM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^claude (?:agent|session) .{1,255} \(pid (\d{1,10})(?: start (.{1,255}))?\)$").unwrap()
    });
    let Some(pid) = FORM.captures(reason).and_then(|captures| captures[1].parse::<u32>().ok()) else { return false };
    if pid == std::process::id() || pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    crate::platform::process_exists(pid as i32)
}

fn quoted_reason(reason: &str) -> String {
    let flat: String = reason
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control() && !matches!(*c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'))
        .map(|c| if matches!(c, '"' | '\u{2bb}' | '\u{2bc}' | '`' | '\u{ff40}' | '\u{2cb}' | '\u{1fef}' | '\u{2035}') { '\'' } else { c })
        .collect();
    if flat.is_empty() {
        return "(no printable name)".into();
    }
    if flat == reason { quote(&flat) } else { format!("{} (not its exact spelling)", quote(&flat)) }
}

#[derive(Debug)]
struct Listed {
    path: PathBuf,
    branch: String,
    lock_reason: Option<String>,
    prunable: bool,
}

fn list_worktrees(root: &Path) -> Result<Vec<Listed>, String> {
    let output = git_output(crate::platform::command("git").arg("-C").arg(root).args(["worktree", "list", "--porcelain"]));
    let output = match output {
        Ok(output) if output.status.success() => output,
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let detail = if stderr.is_empty() { format!("exit {}", output.status.code().unwrap_or(1)) } else { stderr };
            return Err(format!("`git -C {} worktree list` failed: {detail}", root.display()));
        }
        Err(error) => return Err(format!("`git -C {} worktree list` failed: {error}", root.display())),
    };
    let mut listed: Vec<Listed> = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            listed.push(Listed { path: PathBuf::from(path), branch: String::new(), lock_reason: None, prunable: false });
        } else if let Some(entry) = listed.last_mut() {
            if let Some(branch) = line.strip_prefix("branch ") {
                entry.branch = branch.trim_start_matches("refs/heads/").to_string();
            } else if line == "locked" || line.starts_with("locked ") {
                entry.lock_reason = Some(line[6..].trim().to_string());
            } else if line == "prunable" || line.starts_with("prunable ") {
                entry.prunable = true;
            }
        }
    }
    Ok(listed)
}

fn links_back(target: &Path, root: &Path) -> bool {
    let Ok(dot_git) = std::fs::read_to_string(target.join(".git")) else { return false };
    let Some(gitdir) = dot_git.trim().strip_prefix("gitdir:").map(str::trim) else { return false };
    let Ok(admin) = crate::platform::canonicalize(target.join(gitdir)) else { return false };
    let back = admin.join("gitdir");
    if std::fs::symlink_metadata(&back).map_or(true, |metadata| metadata.file_type().is_symlink()) {
        return false;
    }
    let Ok(recorded) = std::fs::read_to_string(&back) else { return false };
    let Ok(recorded) = crate::platform::canonicalize(admin.join(recorded.trim())) else { return false };
    admin.parent().and_then(|parent| crate::platform::canonicalize(parent).ok()) == crate::platform::canonicalize(root.join(".git").join("worktrees")).ok()
        && crate::platform::canonicalize(target.join(".git")).ok() == Some(recorded)
}

fn enter_existing(rt: &Runtime, path: &str, conversation_id: &str) -> ToolOutput {
    let cwd = rt.cwd();
    // The process itself never leaves the startup directory, so a relative
    // `path` resolves against the session's current one.
    let resolved = {
        let raw = Path::new(path);
        if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            cwd.join(raw)
        }
    };
    let Some(root) = crate::worktree_launch::main_repo_root(&cwd) else {
        return plain_error(
            "Cannot enter an existing worktree: the current directory is not in a git repository."
                .into(),
        );
    };
    let real = |dir: &Path| {
        crate::platform::canonicalize(dir).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                format!("ENOENT: no such file or directory, realpath '{}'", dir.display())
            } else {
                error.to_string()
            }
        })
    };
    let (target, root_real, cwd_real) = match (real(&resolved), real(&root), real(&cwd)) {
        (Ok(target), Ok(root_real), Ok(cwd_real)) => (target, root_real, cwd_real),
        (Err(reason), ..) | (_, Err(reason), _) | (.., Err(reason)) => {
            return plain_error(format!("Cannot enter worktree: {path}: {reason}"));
        }
    };
    if target == root_real {
        return plain_error(format!("Cannot enter worktree: {path} is the main working tree, not a linked worktree."));
    }
    if target == cwd_real {
        return plain_error(format!("Cannot enter worktree: {path} is the current working directory."));
    }
    let managed = root_real.join(".claude").join("worktrees");
    if rt.worktree_session().is_some() || resolved.starts_with(&managed) && resolved != managed {
        let managed_real = match crate::platform::canonicalize(&managed) {
            Ok(managed_real) => managed_real,
            Err(_) => {
                return plain_error(format!(
                    "Cannot enter worktree: {} does not exist, so {path} cannot be a worktree managed by Claude Code.",
                    managed.display()
                ));
            }
        };
        if managed_real != managed {
            return plain_error(format!(
                "Cannot enter worktree: {} resolves to {}; the managed worktrees directory must not be a symlink.",
                managed.display(),
                managed_real.display()
            ));
        }
        if !target.starts_with(&managed) || target == managed {
            return plain_error(format!(
                "Cannot enter worktree: {path} is not under {}. Switching from this session is limited to worktrees managed by Claude Code (created under .claude/worktrees/ of this repository).",
                managed.display()
            ));
        }
        if !links_back(&target, &root_real) {
            return plain_error(format!("Cannot enter worktree: {path} is not a linked worktree of {}.", root.display()));
        }
    }
    let listed = match list_worktrees(&root) {
        Ok(listed) => listed,
        Err(error) => return plain_error(error),
    };
    let Some(entry) = listed.into_iter().find(|entry| crate::platform::canonicalize(&entry.path).is_ok_and(|path| path == target)) else {
        return plain_error(format!(
            "Cannot enter worktree: {path} is not a registered worktree of {root}. Run 'git -C {root} worktree list' to see registered worktrees.",
            root = root.display()
        ));
    };
    if entry.prunable {
        return plain_error(format!(
            "Cannot enter worktree: {path} is marked prunable by git (its directory or administrative files are missing or broken)."
        ));
    }
    if entry.lock_reason.as_deref().is_some_and(locked_by_live_session) {
        return plain_error(format!(
            "Cannot enter worktree: {path} belongs to another running Claude Code session (locked: {}). Wait for that session to finish or choose a different worktree.",
            quoted_reason(entry.lock_reason.as_deref().unwrap_or_default())
        ));
    }
    let (worktree_path, branch) = (target, entry.branch);
    let previous = rt.worktree_session();
    let original_cwd = previous
        .as_ref()
        .map(|s| s.original_cwd.clone())
        .unwrap_or_else(|| cwd.clone());
    let pre_enter = previous
        .as_ref()
        .map(|s| s.pre_enter_original_cwd.clone())
        .unwrap_or_else(|| cwd.clone());
    let name = worktree_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let state = WorktreeSession {
        original_cwd,
        pre_enter_original_cwd: pre_enter,
        worktree_path: worktree_path.clone(),
        worktree_name: name,
        worktree_branch: branch,
        original_branch: None,
        original_head_commit: None,
        entered_existing: true,
        hook_based: false,
        session_id: conversation_id.to_string(),
    };
    let message = format!(
        "Entered worktree at {} on branch {}. The session is now working in the worktree. Use ExitWorktree to leave mid-session, or exit the session to be prompted.",
        quote(&worktree_path.display().to_string()),
        quote(&state.worktree_branch),
    );
    relocate(rt, &state);
    let mut output = ToolOutput::ok(message.clone());
    output.result = Some(json!({
        "worktreePath": state.worktree_path.display().to_string(),
        "worktreeBranch": state.worktree_branch,
        "message": message,
    }));
    with_sandbox_note(output, &state.worktree_path)
}

async fn create(rt: &Runtime, name: Option<String>, conversation_id: &str) -> ToolOutput {
    let cwd = {
        let root = rt.policy.lock().unwrap_or_else(|error| error.into_inner()).root.clone();
        crate::session::start_folder::as_root(&rt.cwd(), &root)
    };
    let generated = name.is_none();
    let name = name.unwrap_or_else(generate_name);
    if generated {
        // The generated name is recorded even when creation then fails.
        if let Ok(mut guard) = rt.session.lock() {
            if let Some(session) = guard.as_mut() {
                session.set_slug(&name);
            }
        }
    }
    // A configured hook owns the create: its stdout names the worktree.
    if rt.hooks.has(crate::hooks::HookEvent::WorktreeCreate) {
        let transcript = rt
            .session
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|session| session.path.clone()))
            .unwrap_or_default();
        let created = rt.hooks.run_worktree(
            crate::hooks::HookEvent::WorktreeCreate,
            &name,
            conversation_id,
            &transcript.to_string_lossy(),
        ).await;
        return match created {
            Ok(path) => {
                let path = PathBuf::from(path);
                if !path.exists() {
                    return plain_error(format!("Path \"{}\" does not exist", path.display()));
                }
                if !path.is_dir() {
                    return plain_error(format!("WorktreeCreate hook returned a path that is not a directory: {}. The hook must create the directory before echoing its path.", path.display()));
                }
                let state = WorktreeSession {
                    original_cwd: cwd.clone(),
                    pre_enter_original_cwd: cwd.clone(),
                    worktree_path: path.clone(),
                    worktree_name: name.clone(),
                    worktree_branch: String::new(),
                    original_branch: current_branch(&cwd),
                    original_head_commit: None,
                    entered_existing: false,
                    hook_based: true,
                    session_id: conversation_id.to_string(),
                };
                let message = format!(
                    "Created worktree at {}. The session is now working in the worktree. Use ExitWorktree to leave mid-session, or exit the session to be prompted.",
                    quote(&path.display().to_string()),
                );
                relocate(rt, &state);
                let mut output = ToolOutput::ok(message.clone());
                output.result = Some(json!({
                    "worktreePath": path.display().to_string(),
                    "message": message,
                }));
                with_sandbox_note(output, &path)
            }
            Err(message) if !message.is_empty() => {
                plain_error(format!("Cannot create worktree: {message}"))
            }
            Err(_) => plain_error(
                "Cannot create worktree: the WorktreeCreate hook printed no path.".to_string(),
            ),
        };
    }
    let Some(root) = toplevel(&cwd) else {
        return plain_error(
            "Cannot create a worktree: not in a git repository and no WorktreeCreate hooks are configured. Configure WorktreeCreate/WorktreeRemove hooks in settings.json to use worktree isolation with other VCS systems."
                .into(),
        );
    };
    let encoded = name.replace('/', "+");
    let path = root.join(".claude").join("worktrees").join(&encoded);
    let branch = format!("worktree-{encoded}");
    let original_branch = current_branch(&cwd);
    let original_head = head_commit(&root);
    if let Some(commit) = original_head.as_deref() {
        let _ = crate::worktree_fill::offered(conversation_id, &root, &path, &branch, commit, &cwd).await;
    }
    let mut created = crate::platform::command("git");
    created.arg("-C").arg(&root);
    let lazy = crate::worktree_launch::lazy_fetch(&root, None);
    lazy.apply(&mut created);
    let prefetch_failure = original_head.as_deref().and_then(|head| lazy.prefetch(&root, head, crate::worktree_launch::PREFETCH_MINUTES));
    let created = git_output(created.args(["worktree", "add", "-b", &branch]).arg(&path).arg("HEAD"));
    match created {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let hint = match &prefetch_failure {
                Some(failure) => format!("\n{failure}"),
                None if lazy.in_force => lazy.hint(&stderr, original_head.as_deref().unwrap_or("")),
                None => String::new(),
            };
            return plain_error(format!("Cannot create worktree: {stderr}{hint}"));
        }
        Err(error) => {
            return plain_error(format!("Cannot create worktree: {error}"));
        }
    }
    let state = WorktreeSession {
        original_cwd: cwd.clone(),
        pre_enter_original_cwd: cwd.clone(),
        worktree_path: path.clone(),
        worktree_name: name.clone(),
        worktree_branch: branch.clone(),
        original_branch,
        original_head_commit: original_head,
        entered_existing: false,
        hook_based: false,
        session_id: conversation_id.to_string(),
    };
    let message = format!(
        "Created worktree at {} on branch {}. The session is now working in the worktree. Use ExitWorktree to leave mid-session, or exit the session to be prompted.",
        quote(&path.display().to_string()),
        quote(&branch),
    );
    relocate(rt, &state);
    let mut output = ToolOutput::ok(message.clone());
    output.result = Some(json!({
        "worktreePath": path.display().to_string(),
        "worktreeBranch": branch,
        "message": message,
    }));
    with_sandbox_note(output, &path)
}

fn with_sandbox_note(mut output: ToolOutput, dir: &Path) -> ToolOutput {
    if let Some(note) = crate::sandbox::root_move_hold::kept_on_note(dir, false) {
        output.content = format!("{} {note}", output.content);
        if let Some(result) = output.result.as_mut().and_then(Value::as_object_mut) {
            result.insert("sandboxNote".into(), json!(note));
        }
    }
    output
}

fn relocate(rt: &Runtime, state: &WorktreeSession) {
    let previous = rt.cwd();
    let path = state.worktree_path.clone();
    let branch = state.worktree_branch.clone();
    crate::sandbox::root_move_hold::hold_through_root_move();
    rt.set_cwd(path.clone());
    rt.hooks.set_cwd(path.clone());
    crate::sandbox::refresh_session();
    rt.set_worktree(Some(state.clone()));
    if let Ok(mut guard) = rt.session.lock() {
        if let Some(session) = guard.as_mut() {
            session.set_location(path.clone(), branch);
            session.record_relocated(&path);
            session.record_worktree_state(Some(&state));
            session.record_atis();
        }
    }
    rt.set_pending_env(pending_env(rt, &previous, &path, true));
}

fn pending_env(rt: &Runtime, previous: &Path, path: &Path, entering: bool) -> PendingEnv {
    let extra_dirs = crate::config::effective_additional_dirs(previous, &rt.additional_dirs);
    PendingEnv {
        attachment: crate::transcript::attach_environment_update(
            previous,
            path,
            entering,
            &extra_dirs,
            crate::config::is_git_repo(path),
        ),
        text: crate::transcript::environment_update_text(previous, path, entering),
    }
}

fn changes(path: &Path, head: Option<&str>) -> (usize, usize) {
    let files = git(path, &["status", "--porcelain"])
        .map(|out| out.lines().filter(|line| !line.trim().is_empty()).count())
        .unwrap_or(0);
    let commits = head
        .and_then(|head| git(path, &["rev-list", "--count", &format!("{head}..HEAD")]).ok())
        .and_then(|out| out.parse::<usize>().ok())
        .unwrap_or(0);
    (files, commits)
}

const STATUS_ARGS: [&str; 5] = ["--no-optional-locks", "status", "--porcelain", "--untracked-files=normal", "--ignore-submodules=dirty"];
const CONFIRM_THEN_DISCARD: &str =
    "Confirm with the user, then re-invoke with discard_changes: true \u{2014} or use action: \"keep\" to preserve the worktree.";
const REFUSE_UNCONFIRMED: &str = "Refusing to remove without explicit confirmation. Confirm with the user, then re-invoke with discard_changes: true to proceed \u{2014} or use action: \"keep\" to preserve the worktree.";
const CONNECTOR_DOWNLOADS: &str = "connector-downloads";

#[derive(Debug, Clone, PartialEq)]
enum Head {
    NotRead,
    Unreadable,
    LikeItsBranch,
    ItsBranch,
    AnotherBranch(String),
    Detached,
}

#[derive(Debug, Clone, PartialEq)]
struct AtStake {
    head: Head,
    commits: Option<usize>,
    on_kept_branch: Option<Option<usize>>,
}

fn git_raw(cwd: &Path, args: &[&str]) -> Option<(i32, String, String)> {
    let output = git_output(crate::platform::command("git").arg("-C").arg(cwd).args(args)).ok()?;
    Some((
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    ))
}

fn count_commits(path: &Path, include: &[&str], exclude: &[&str]) -> Option<usize> {
    let excluded: Vec<String> = exclude.iter().map(|commit| format!("^{commit}")).collect();
    let mut args = vec!["rev-list", "--count"];
    args.extend_from_slice(include);
    args.extend(excluded.iter().map(String::as_str));
    args.push("--");
    let (code, stdout, _) = git_raw(path, &args)?;
    let count = stdout.trim();
    (code == 0 && !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit())).then(|| count.parse().ok()).flatten()
}

fn branch_absent(path: &Path, branch: &str) -> bool {
    let reference = format!("refs/heads/{branch}");
    git_raw(path, &["for-each-ref", "--count=1", "--format=%(refname)", &reference])
        .is_some_and(|(code, stdout, stderr)| code == 0 && stdout.trim().is_empty() && stderr.trim().is_empty())
}

fn folded_name(name: &str) -> String {
    crate::unicode_norm::nfc(
        &crate::unicode_norm::nfkd(name).to_lowercase().to_uppercase().to_lowercase().replace("i\u{307}", "i").replace('\u{3c2}', "\u{3c3}"),
    )
}

fn read_head(state: &WorktreeSession) -> Option<AtStake> {
    let branch = state.worktree_branch.as_str();
    if state.hook_based || branch.is_empty() {
        return None;
    }
    let path = state.worktree_path.as_path();
    let own = format!("refs/heads/{branch}");
    let (code, stdout, stderr) = git_raw(path, &["symbolic-ref", "-q", "HEAD"]).unwrap_or((-1, String::new(), String::new()));
    let line = stdout.strip_suffix('\n').map(|rest| rest.strip_suffix('\r').unwrap_or(rest)).unwrap_or(&stdout);
    let current = line.strip_prefix("refs/heads/").filter(|name| !name.is_empty());
    let detached = code == 1 && stdout.trim().is_empty() && stderr.trim().is_empty();
    let at = |head: Head, commits: Option<usize>| Some(AtStake { head, commits, on_kept_branch: None });
    let start = state.original_head_commit.as_deref();
    match current {
        None if !detached => at(Head::Unreadable, None),
        Some(name) if name != branch && folded_name(name) == folded_name(branch) => at(Head::LikeItsBranch, None),
        Some(name) if name == branch => at(Head::ItsBranch, start.and_then(|start| count_commits(path, &[&own], &[start]))),
        Some(name) => {
            let theirs = format!("refs/heads/{name}");
            let commits = start.and_then(|start| {
                count_commits(path, &[&own], &[&theirs, start]).or_else(|| branch_absent(path, branch).then_some(0))
            });
            at(Head::AnotherBranch(name.to_string()), commits)
        }
        None => at(
            Head::Detached,
            start.and_then(|start| {
                count_commits(path, &[&own, "HEAD"], &[start])
                    .or_else(|| if branch_absent(path, branch) { count_commits(path, &["HEAD"], &[start]) } else { None })
            }),
        ),
    }
}

fn at_stake(state: &WorktreeSession, read_heads: bool) -> AtStake {
    let path = state.worktree_path.as_path();
    let start = state.original_head_commit.as_deref();
    let read = if read_heads { read_head(state) } else { None };
    let Some(read) = read else {
        return AtStake { head: Head::NotRead, commits: start.and_then(|start| count_commits(path, &["HEAD"], &[start])), on_kept_branch: None };
    };
    let Head::AnotherBranch(other) = &read.head else { return read };
    if read.commits != Some(0) {
        return read;
    }
    let kept = start.and_then(|start| count_commits(path, &[&format!("refs/heads/{other}")], &[start]));
    if kept == Some(0) {
        return read;
    }
    AtStake { head: read.head.clone(), commits: Some(0), on_kept_branch: Some(kept) }
}

fn where_commits(head: &Head, branch: &str) -> String {
    match head {
        Head::AnotherBranch(_) | Head::LikeItsBranch => format!("on {branch} that the worktree's current branch doesn't have"),
        Head::Detached => format!("on {branch} or at the detached HEAD"),
        Head::ItsBranch | Head::Unreadable | Head::NotRead => format!("on {branch}"),
    }
}

fn work_summary(state: &WorktreeSession, read_heads: bool) -> Option<(usize, AtStake)> {
    let path = state.worktree_path.as_path();
    let (code, stdout, _) = git_raw(path, &STATUS_ARGS)?;
    if code != 0 {
        return None;
    }
    let files = stdout.split('\n').filter(|line| !line.trim().is_empty()).count();
    state.original_head_commit.as_ref()?;
    let stake = at_stake(state, read_heads);
    if stake.commits.is_none() || stake.on_kept_branch == Some(None) {
        return None;
    }
    Some((files, stake))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Downloads {
    Count(usize),
    Unknown,
}

pub(crate) fn connector_downloads_name(name: &str) -> bool {
    let folded: String = name.to_lowercase().replace('\u{17f}', "s").chars().filter(|c| !matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}')).collect();
    folded.strip_prefix(CONNECTOR_DOWNLOADS).is_some_and(|rest| {
        let rest = rest.trim_start_matches(['.', ' ']);
        rest.is_empty() || rest.starts_with(':')
    })
}

pub(crate) fn connector_downloads(worktree: &Path) -> Downloads {
    let entries = match std::fs::read_dir(worktree) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Downloads::Count(0),
        Err(_) => return Downloads::Unknown,
    };
    let mut total = 0;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !connector_downloads_name(&name) {
            continue;
        }
        let folder = worktree.join(&name);
        if !std::fs::metadata(&folder).is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        let Ok(inside) = std::fs::read_dir(&folder) else { return Downloads::Unknown };
        let saved = inside
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name != ".gitignore" && !(name.starts_with('.') && name.len() > ".from.json".len() + 1 && name.ends_with(".from.json")))
            .count();
        if saved == 0 {
            continue;
        }
        let ignore = folder.join(".gitignore");
        match std::fs::symlink_metadata(&ignore) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(meta) if meta.is_file() && meta.len() <= 3 && matches!(std::fs::read(&ignore).as_deref(), Ok(b"*" | b"*\n" | b"*\r\n")) => total += saved,
            _ => return Downloads::Unknown,
        }
    }
    Downloads::Count(total)
}

pub(crate) fn holds_no_connector_downloads(worktree: &Path) -> bool {
    connector_downloads(worktree) == Downloads::Count(0)
}

const WAIT_FOR_TASK: &str = "Wait for the task to finish, or ask the user before stopping it, then call this tool again \u{2014} or use action: \"keep\" to preserve the worktree.";

fn running_task_clause(rt: &Runtime, worktree: &Path) -> String {
    let active = crate::tools::task::task_running_in(worktree, rt.agent_task_id())
        .or_else(|| rt.running_tasks().into_iter().find(|task| task.task_type == "local_workflow").map(|task| task.task_id));
    match active {
        Some(task) => format!(
            " Nothing was removed: task {task} is still running and may be working in this worktree, and removing the worktree now could lose that work or land it in the main checkout."
        ),
        None => String::new(),
    }
}

fn discard_refusal(state: &WorktreeSession, read_heads: bool, running: &str) -> Option<String> {
    let path = quote(&state.worktree_path.display().to_string());
    let Some((files, stake)) = work_summary(state, read_heads) else {
        return Some(format!("Could not verify worktree state at {path}.{running} {REFUSE_UNCONFIRMED}"));
    };
    let commits = stake.commits.unwrap_or(0);
    let downloads = connector_downloads(&state.worktree_path);
    if downloads == Downloads::Unknown && files == 0 && commits == 0 {
        return Some(format!(
            "Could not check the worktree's {CONNECTOR_DOWNLOADS} folder, which may hold files saved from connectors that removing the worktree would delete.{running} {REFUSE_UNCONFIRMED}"
        ));
    }
    if files > 0 || commits > 0 || downloads != Downloads::Count(0) {
        let mut parts = Vec::new();
        if files > 0 {
            parts.push(format!("{files} uncommitted {}", if files == 1 { "file" } else { "files" }));
        }
        if commits > 0 {
            let branch = if state.worktree_branch.is_empty() { "the worktree branch".to_string() } else { quote(&state.worktree_branch) };
            parts.push(format!("{commits} {} {}", if commits == 1 { "commit" } else { "commits" }, where_commits(&stake.head, &branch)));
        }
        match downloads {
            Downloads::Unknown => parts.push(format!(
                "a {CONNECTOR_DOWNLOADS} folder that could not be checked, which may hold files saved from connectors that git doesn't track"
            )),
            Downloads::Count(0) => {}
            Downloads::Count(count) => parts.push(format!(
                "{} saved from connectors in {CONNECTOR_DOWNLOADS}, a folder git doesn't track",
                if count == 1 { "1 item".to_string() } else { format!("{count} items") }
            )),
        }
        return Some(format!("Worktree has {}. Removing will discard this work permanently.{running} {CONFIRM_THEN_DISCARD}", parts.join(" and ")));
    }
    if let Some(Some(kept)) = stake.on_kept_branch {
        return Some(format!(
            "The worktree is now on another branch, which has {kept} {} that this session's starting commit lacks. Removing the worktree keeps that branch, so no commit is lost, but the user may still be working there.{running} {CONFIRM_THEN_DISCARD}",
            if kept == 1 { "commit" } else { "commits" }
        ));
    }
    (!running.is_empty()).then(|| format!("{} {WAIT_FOR_TASK}", running.trim_start()))
}

pub(crate) enum ExitCheck {
    Left(&'static str),
    Ask(String),
}

pub(crate) fn exit_check(rt: &Runtime, input: &Value, auto_mode: bool) -> Option<ExitCheck> {
    let discard = input.get("discard_changes").and_then(Value::as_bool) == Some(true);
    let Some(state) = rt.worktree_session() else {
        return discard.then_some(ExitCheck::Left("The session left its worktree before this call ran."));
    };
    if !discard || input.get("action").and_then(Value::as_str) != Some("remove") {
        return None;
    }
    let refusal = discard_refusal(&state, !auto_mode, &running_task_clause(rt, &state.worktree_path))?;
    let found = refusal
        .strip_suffix(&format!(" {CONFIRM_THEN_DISCARD}"))
        .or_else(|| refusal.strip_suffix(&format!(" {REFUSE_UNCONFIRMED}")))
        .or_else(|| refusal.strip_suffix(&format!(" {WAIT_FOR_TASK}")))
        .unwrap_or(&refusal);
    Some(ExitCheck::Ask(found.replace("Nothing was removed: task", "Task")))
}

pub async fn exit(rt: &Runtime, input: &Value) -> ToolOutput {
    let action = input.get("action").and_then(Value::as_str);
    if !matches!(action, Some("keep") | Some("remove")) {
        return schema_error(
            "ExitWorktree",
            json!([{
                "code": "invalid_value",
                "values": ["keep", "remove"],
                "path": ["action"],
                "message": "Invalid option: expected one of \"keep\"|\"remove\"",
            }]),
        );
    }
    let action = action.unwrap_or("keep");
    let Some(state) = rt.worktree_session() else {
        return ToolOutput::err(NO_OP);
    };
    let discard = input
        .get("discard_changes")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if action == "remove" && (state.entered_existing || state.original_cwd.starts_with(&state.worktree_path)
        || state.pre_enter_original_cwd.starts_with(&state.worktree_path))
    {
        return ToolOutput::err(format!(
            "This session is not the owner of the worktree at {} — it either entered a pre-existing worktree via EnterWorktree({{path}}) or resumed into a checkout whose liveness lock another running Claude Code session still holds — so this tool will not remove it. Use action: \"keep\" to return to {}. If no other session is using it, remove it yourself with `git worktree remove`; while a live session's lock is present, git will refuse and name the owner.",
            quote(&state.worktree_path.display().to_string()),
            quote(&state.original_cwd.display().to_string()),
        ));
    }
    if action == "remove" {
        let running = running_task_clause(rt, &state.worktree_path);
        if !running.is_empty() {
            return ToolOutput::err(format!("{} {WAIT_FOR_TASK}", running.trim_start()));
        }
        if let Some(refusal) = (!discard).then(|| discard_refusal(&state, crate::flags::on("tengu_wary_ladle"), "")).flatten() {
            return ToolOutput::err(refusal);
        }
    }
    let (files, commits) = changes(&state.worktree_path, state.original_head_commit.as_deref());
    let worktree = state.worktree_path.clone();
    // A `--worktree` session holds a liveness lock on its worktree; leaving
    // releases it, and git refuses to remove a locked worktree.
    crate::worktree_launch::unlock_owned(&state);
    let branch = state.worktree_branch.clone();
    let restored = state.original_cwd.clone();
    let back = format!("Session is now back in {}.", quote(&restored.display().to_string()));
    if action == "keep" {
        restore(rt, &state);
        let on_branch = if branch.is_empty() {
            String::new()
        } else {
            format!(" on branch {}", quote(&branch))
        };
        let message = format!(
            "Exited worktree. Your work is preserved at {}{on_branch}. {back}",
            quote(&worktree.display().to_string()),
        );
        let mut output = ToolOutput::ok(message.clone());
        output.result = Some(json!({
            "action": "keep",
            "originalCwd": restored.display().to_string(),
            "worktreePath": worktree.display().to_string(),
            "worktreeBranch": branch,
            "restoredCwd": restored.display().to_string(),
            "originalCwdMissing": false,
            "message": message,
        }));
        return with_sandbox_note(output, &restored);
    }
    // A configured hook owns the removal for other version-control systems; it
    // runs instead of `git worktree remove`.
    let removed = if rt.hooks.has(crate::hooks::HookEvent::WorktreeRemove) {
        let transcript = rt
            .session
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|session| session.path.clone()))
            .unwrap_or_default();
        rt.hooks
            .run_worktree(
                crate::hooks::HookEvent::WorktreeRemove,
                &worktree.to_string_lossy(),
                &state.session_id,
                &transcript.to_string_lossy(),
            ).await
            .is_ok()
            && !worktree.exists()
    } else {
        let mut remove = agent_git(&restored);
        remove.args(["worktree", "remove"]);
        if discard {
            remove.arg("--force");
        }
        git_output(remove.arg(&worktree))
            .map(|output| output.status.success())
            .unwrap_or(false)
    };
    if !removed && worktree.exists() {
        restore(rt, &state);
        let message = format!(
            "Exited worktree but could not remove it — kept at {}. {back}",
            quote(&worktree.display().to_string()),
        );
        let mut output = ToolOutput::ok(message.clone());
        output.result = Some(json!({
            "action": "remove",
            "originalCwd": restored.display().to_string(),
            "worktreePath": worktree.display().to_string(),
            "worktreeBranch": branch,
            "discardedFiles": 0,
            "discardedCommits": 0,
            "restoredCwd": restored.display().to_string(),
            "originalCwdMissing": false,
            "message": message,
        }));
        return with_sandbox_note(output, &restored);
    }
    if !state.entered_existing {
        let _ = git(&restored, &["branch", "-D", &branch]);
    }
    restore(rt, &state);
    let mut discarded = Vec::new();
    if commits > 0 {
        discarded.push(format!(
            "{commits} {}",
            if commits == 1 { "commit" } else { "commits" }
        ));
    }
    if files > 0 {
        discarded.push(format!(
            "{files} uncommitted {}",
            if files == 1 { "file" } else { "files" }
        ));
    }
    let discarded = if discarded.is_empty() {
        String::new()
    } else {
        format!(" Discarded {}.", discarded.join(" and "))
    };
    let message = format!(
        "Exited and removed worktree at {}.{discarded} {back}",
        quote(&worktree.display().to_string()),
    );
    let mut output = ToolOutput::ok(message.clone());
    output.result = Some(json!({
        "action": "remove",
        "originalCwd": restored.display().to_string(),
        "worktreePath": worktree.display().to_string(),
        "worktreeBranch": branch,
        "discardedFiles": files,
        "discardedCommits": commits,
        "restoredCwd": restored.display().to_string(),
        "originalCwdMissing": false,
        "message": message,
    }));
    with_sandbox_note(output, &restored)
}

fn restore(rt: &Runtime, state: &WorktreeSession) {
    let path = state.original_cwd.clone();
    let branch = current_branch(&path)
        .or_else(|| Some("HEAD".to_string()))
        .unwrap_or_else(|| "HEAD".to_string());
    crate::sandbox::root_move_hold::hold_through_root_move();
    rt.set_cwd(path.clone());
    rt.hooks.set_cwd(path.clone());
    crate::sandbox::refresh_session();
    rt.set_worktree(None);
    if let Ok(mut guard) = rt.session.lock() {
        if let Some(session) = guard.as_mut() {
            session.set_location(path.clone(), branch);
            session.record_relocated(&path);
            session.record_worktree_state(None);
            session.record_atis();
        }
    }
    rt.set_pending_env(pending_env(rt, &state.worktree_path, &path, false));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn unresponsive_git_fails_closed_even_after_partial_output() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "printf main; exec /bin/sleep 5"]);
        let error = bounded_git(&mut cmd, std::time::Duration::from_millis(50)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    }

    #[cfg(unix)]
    #[test]
    fn agent_git_keeps_only_absolute_path_entries() {
        let command = agent_git(Path::new("/"));
        let path = command.get_envs().find(|(key, _)| *key == "PATH").and_then(|(_, value)| value).map(|value| value.to_string_lossy().into_owned());
        let inherited = crate::runtime_env::var("PATH").ok();
        assert_eq!(path, inherited.as_deref().map(crate::plugin_market::git_env::absolute_path));
        if let Some(path) = path {
            assert!(path == "/dev/null" || path.split(':').all(|entry| entry.starts_with('/')), "{path}");
        }
    }

    fn run(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git").arg("-C").arg(dir).args(args).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").output().expect("git runs");
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn commit(dir: &Path, name: &str) -> String {
        std::fs::write(dir.join(name), name).unwrap();
        run(dir, &["add", name]);
        run(dir, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", name]);
        run(dir, &["rev-parse", "HEAD"])
    }

    fn scratch() -> PathBuf {
        crate::platform::canonicalize(crate::util::test_kit::scratch("exit-worktree")).unwrap()
    }

    fn session(dir: &Path, start: Option<String>) -> WorktreeSession {
        WorktreeSession {
            original_cwd: dir.to_path_buf(),
            pre_enter_original_cwd: dir.to_path_buf(),
            worktree_path: dir.to_path_buf(),
            worktree_name: "wt".into(),
            worktree_branch: "wt".into(),
            original_branch: Some("main".into()),
            original_head_commit: start,
            entered_existing: false,
            hook_based: false,
            session_id: "s".into(),
        }
    }

    #[tokio::test]
    async fn removing_a_launch_folder_or_running_workflow_keeps_the_checkout() {
        let dir = scratch();
        let rt = Runtime::for_test(&dir);
        let input = json!({"action":"remove","discard_changes":true});
        let mut state = session(&dir, None);
        *rt.worktree.lock().unwrap() = Some(state.clone());
        assert!(exit(&rt, &input).await.is_error);
        assert!(rt.worktree_session().is_some());
        state.original_cwd = dir.parent().unwrap().to_path_buf();
        state.pre_enter_original_cwd = state.original_cwd.clone();
        *rt.worktree.lock().unwrap() = Some(state);
        rt.task_started(crate::tools::TaskInfo {
            task_id: "w12345678".into(), run_id: "r1".into(), description: "audit".into(),
            task_type: "local_workflow".into(), subagent_type: None,
        });
        assert!(exit(&rt, &input).await.is_error);
        assert!(rt.worktree_session().is_some());
        assert!(dir.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn worktree_names_are_refused_as_the_schema_refuses_them() {
        let segment = "Invalid worktree name \"feature//x\": each \"/\"-separated segment must be non-empty and contain only letters, digits, dots, underscores, and dashes";
        assert_eq!(name_error("feature//x").as_deref(), Some(segment));
        assert!(name_error("/lead").is_some() && name_error("trail/").is_some());
        assert_eq!(name_error(&"\u{1f600}".repeat(33)).as_deref(), Some("Invalid worktree name: must be 64 characters or fewer (got 66)"));
        assert_eq!(
            name_error("x/Connector-Downloads..").as_deref(),
            Some("Invalid worktree name \"x/Connector-Downloads..\": Claude Code keeps this name for its downloads folder. Choose another name. To reopen an existing worktree with this name, start Claude Code in that worktree's folder.")
        );
        assert_eq!(name_error("feature/x.y_z-1"), None);
    }

    #[test]
    fn entering_reads_registrations_locks_and_prunable_worktrees_as_git_lists_them() {
        let scratch = scratch();
        let dir = scratch.as_path();
        run(dir, &["init", "-q", "-b", "main"]);
        commit(dir, "a");
        let parent = crate::platform::parent_pid();
        let held = dir.join("held");
        let gone = dir.join("gone");
        run(dir, &["worktree", "add", "-q", "-b", "held", &held.to_string_lossy()]);
        run(dir, &["worktree", "add", "-q", "-b", "gone", &gone.to_string_lossy()]);
        let reason = format!("claude session held (pid {parent})");
        run(dir, &["worktree", "lock", "--reason", &reason, &held.to_string_lossy()]);
        std::fs::remove_dir_all(&gone).unwrap();
        let listed = list_worktrees(dir).unwrap();
        let held = listed.iter().find(|entry| entry.path.ends_with("held")).unwrap();
        assert_eq!((held.branch.as_str(), held.lock_reason.as_deref(), held.prunable), ("held", Some(reason.as_str()), false));
        assert!(listed.iter().find(|entry| entry.path.ends_with("gone")).unwrap().prunable);
        assert!(locked_by_live_session(&reason));
        assert!(!locked_by_live_session(&format!("claude session held (pid {})", std::process::id())));
        assert!(!locked_by_live_session("kept by hand"));
        assert_eq!(quoted_reason(&reason), format!("\u{201c}{reason}\u{201d}"));
        assert_eq!(quoted_reason("a\tb"), "\u{201c}a b\u{201d} (not its exact spelling)");
        let missing = list_worktrees(&dir.join("nowhere")).unwrap_err();
        assert!(missing.starts_with(&format!("`git -C {} worktree list` failed: ", dir.join("nowhere").display())), "{missing}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn discard_refusal_names_where_the_commits_are() {
        let scratch = scratch();
        let dir = scratch.as_path();
        run(dir, &["init", "-q", "-b", "main"]);
        let start = commit(dir, "a");
        run(dir, &["checkout", "-q", "-b", "wt"]);
        let state = session(dir, Some(start.clone()));
        assert_eq!(discard_refusal(&state, true, ""), None);
        let running = " Nothing was removed: task b42 is still running and may be working in this worktree, and removing the worktree now could lose that work or land it in the main checkout.";
        assert_eq!(
            discard_refusal(&state, true, running).unwrap(),
            format!("{} {WAIT_FOR_TASK}", running.trim_start())
        );
        commit(dir, "b");
        commit(dir, "c");
        std::fs::write(dir.join("loose"), "x").unwrap();
        let at = quote("wt");
        assert_eq!(
            discard_refusal(&state, true, "").unwrap(),
            format!("Worktree has 1 uncommitted file and 2 commits on {at}. Removing will discard this work permanently. {CONFIRM_THEN_DISCARD}")
        );
        assert_eq!(
            discard_refusal(&state, true, running).unwrap(),
            format!("Worktree has 1 uncommitted file and 2 commits on {at}. Removing will discard this work permanently.{running} {CONFIRM_THEN_DISCARD}")
        );
        std::fs::remove_file(dir.join("loose")).unwrap();
        run(dir, &["checkout", "-q", "--detach"]);
        commit(dir, "d");
        assert_eq!(
            discard_refusal(&state, true, "").unwrap(),
            format!("Worktree has 3 commits on {at} or at the detached HEAD. Removing will discard this work permanently. {CONFIRM_THEN_DISCARD}")
        );
        assert_eq!(
            discard_refusal(&state, false, "").unwrap(),
            format!("Worktree has 3 commits on {at}. Removing will discard this work permanently. {CONFIRM_THEN_DISCARD}")
        );
        run(dir, &["checkout", "-q", "-b", "other", "wt"]);
        assert_eq!(
            discard_refusal(&state, true, "").unwrap(),
            format!("The worktree is now on another branch, which has 2 commits that this session's starting commit lacks. Removing the worktree keeps that branch, so no commit is lost, but the user may still be working there. {CONFIRM_THEN_DISCARD}")
        );
        assert_eq!(
            discard_refusal(&session(dir, None), true, "").unwrap(),
            format!("Could not verify worktree state at {}. {REFUSE_UNCONFIRMED}", quote(&dir.display().to_string()))
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_always_allow_rule_from_a_worktree_is_saved_at_the_repository_root() {
        let repo = scratch();
        run(&repo, &["init", "-q", "-b", "main"]);
        commit(&repo, "a");
        let worktree = repo.join(".claude").join("worktrees").join("feature");
        run(&repo, &["worktree", "add", "-q", "-b", "feature", &worktree.to_string_lossy()]);
        let worktree = crate::platform::canonicalize(&worktree).unwrap();
        let at_root = repo.join(".claude").join("settings.local.json");
        let own = worktree.join(".claude").join("settings.local.json");
        let store = if cfg!(unix) { &at_root } else { &own };
        assert_eq!(&crate::config::local_settings_file(&worktree), store);
        crate::config::write_settings_local_rule(&worktree, "allow", "Bash(ls:*)").unwrap();
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(store).unwrap()).unwrap();
        assert_eq!(saved["permissions"]["allow"], json!(["Bash(ls:*)"]));
        assert_eq!(own.exists(), cfg!(not(unix)));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn connector_downloads_count_only_claude_ignored_folders() {
        let dir = scratch();
        let folder = dir.join("connector-downloads");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("a.pdf"), "x").unwrap();
        std::fs::write(folder.join(".a.pdf.from.json"), "{}").unwrap();
        assert_eq!(connector_downloads(&dir), Downloads::Count(0));
        std::fs::write(folder.join(".gitignore"), "*\n").unwrap();
        assert_eq!(connector_downloads(&dir), Downloads::Count(1));
        std::fs::write(folder.join(".gitignore"), "*.pdf").unwrap();
        assert_eq!(connector_downloads(&dir), Downloads::Unknown);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
