//! The rules that look at what a tool call did: it read or wrote a file that
//! holds secrets, or printed the environment.

use duet_protocol::thread::body::ToolCall;
use serde_json::{Value, json};

use super::{Secrets, redacted};
use crate::handoff::is_secret_path;

/// Names of input fields that hold a path, or a pattern for paths.
const PATH_FIELDS: [&str; 6] = ["path", "file", "glob", "uri", "dir", "cwd"];

/// Names of input fields that hold a shell command, or part of one.
const COMMAND_FIELDS: [&str; 7] = ["command", "cmd", "script", "args", "argv", "chars", "code"];

/// The longest text taken for a path.
const MAX_PATH: usize = 1_024;

/// What a tool call names.
#[derive(Default)]
struct Named {
    paths: Vec<String>,
    commands: Vec<String>,
}

impl Secrets {
    /// `call` without its secrets, not cut yet.
    pub(super) fn tool(&self, call: ToolCall) -> ToolCall {
        let named = named(&call);
        let is_secret = |path: &String| holds_secrets(path);
        let paths = named.paths.iter().filter(|path| is_secret(path)).cloned();
        let words = named.commands.iter().flat_map(|command| words(command));
        let words: Vec<String> = words.filter(is_secret).collect();
        let found = named.paths.iter().any(is_secret) || !words.is_empty();
        if found {
            let gone = redacted("secret file");
            // A word of a command that only sounds like a secret file may be
            // a secret itself, so it is not shown.
            let words = words.into_iter().filter(|word| word.contains(['/', '.']));
            let shown: Vec<String> = paths.chain(words).map(|path| self.text(&path)).collect();
            return ToolCall {
                name: self.text(&call.name),
                input: json!({"path": shown, "input": gone}).to_string(),
                output: gone,
                ..call
            };
        }
        let dumps = named
            .commands
            .iter()
            .any(|command| dumps_environment(command) || reads_environment(command, &call.input));
        ToolCall {
            name: self.text(&call.name),
            input: self.text(&call.input),
            output: if dumps {
                redacted("environment")
            } else {
                self.text(&call.output)
            },
            ..call
        }
    }
}

/// Files that hold a login and have no telling name.
const LOGINS: [&str; 4] = [
    ".codex/auth.json",
    "gh/hosts.yml",
    "containers/auth.json",
    ".cargo/credentials",
];

/// Whether a path names a file with secrets: the rule of handoffs and code
/// access, and a few more that people's agents read.
fn holds_secrets(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    // `prod.env`, but not JavaScript's `process.env` and `import.meta.env`.
    let is_env = lower.ends_with(".env") && !IN_CODE.iter().any(|code| lower.ends_with(code));
    is_env || LOGINS.iter().any(|login| lower.ends_with(login)) || is_secret_path(path)
}

/// What the environment is called in code.
const IN_CODE: [&str; 3] = ["process.env", "meta.env", "os.environ"];

/// Whether a command reads the environment of a process, or runs a line of
/// code that has all of its own.
fn reads_environment(command: &str, input: &str) -> bool {
    const RUNS_CODE: [&str; 5] = ["python", "python3", "node", "bun", "deno"];
    let words = words(command);
    let of_a_process = |word: &String| word.starts_with("/proc/") && word.ends_with("/environ");
    let program = |word: &String| RUNS_CODE.contains(&base(word));
    words.iter().any(of_a_process)
        || (words.iter().any(program)
            && words
                .iter()
                .any(|word| matches!(word.as_str(), "-c" | "-e" | "-p" | "eval"))
            && IN_CODE.iter().any(|code| input.contains(code)))
}

/// A program's name without its directory.
fn base(program: &str) -> &str {
    program.rsplit('/').next().unwrap_or(program)
}

fn named(call: &ToolCall) -> Named {
    let mut named = Named::default();
    match serde_json::from_str(&call.input) {
        Ok(input) => collect(&input, "", &mut named),
        // Not JSON, such as a patch or a command by itself.
        Err(_) => {
            named.paths.extend(patched(&call.input));
            if named.paths.is_empty() {
                named.commands.push(call.input.clone());
            }
        },
    }
    named
}

fn collect(value: &Value, field: &str, named: &mut Named) {
    match value {
        Value::Object(fields) => {
            for (field, value) in fields {
                collect(value, field, named);
            }
        },
        Value::Array(items) => {
            let words: Option<Vec<&str>> = items.iter().map(Value::as_str).collect();
            match words {
                // `["env"]` and `["sh", "-c", "cat .env"]`.
                Some(words) if is_one_of(field, &COMMAND_FIELDS) => {
                    named.commands.push(words.join(" "));
                    named.commands.extend(words.into_iter().map(str::to_owned));
                },
                _ => {
                    for item in items {
                        collect(item, field, named);
                    }
                },
            }
        },
        Value::String(text) => {
            let patched = patched(text);
            if !patched.is_empty() {
                named.paths.extend(patched);
            } else if is_one_of(field, &COMMAND_FIELDS) || field.is_empty() {
                named.commands.push(text.clone());
            } else if is_one_of(field, &PATH_FIELDS) {
                // What is shown as a path must be one: `file_content` is not.
                if text.contains('\n') || text.len() > MAX_PATH {
                    named.commands.push(text.clone());
                } else {
                    named.paths.push(text.clone());
                }
            }
        },
        Value::Null | Value::Bool(_) | Value::Number(_) => {},
    }
}

fn is_one_of(field: &str, names: &[&str]) -> bool {
    let field = field.to_ascii_lowercase();
    names.iter().any(|name| field.contains(name))
}

/// The files that a patch names, in `apply_patch`'s form or in git's.
fn patched(text: &str) -> Vec<String> {
    const HEADERS: [&str; 7] = [
        "*** Add File: ",
        "*** Update File: ",
        "*** Delete File: ",
        "*** Move to: ",
        "+++ ",
        "--- ",
        "rename to ",
    ];
    if !text.contains("*** Begin Patch") && !text.contains("\n+++ ") {
        return Vec::new();
    }
    text.lines()
        .filter_map(|line| HEADERS.iter().find_map(|header| line.strip_prefix(header)))
        .map(|path| path.trim().to_owned())
        .collect()
}

/// The words of a shell command, those inside quotes and after redirections
/// included. Splitting too much finds more, and that is what counts here.
fn words(command: &str) -> Vec<String> {
    let splits = |c: char| c.is_whitespace() || "\"'`;|&<>(){}=,$@:\\".contains(c);
    // With a backslash or quote taken out of the middle, too: `.e\nv`,
    // `.e""nv`.
    let plain: String = command.chars().filter(|c| !"\"'\\".contains(*c)).collect();
    command
        .split(splits)
        .chain(plain.split(splits))
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Whether any command in `line` prints the whole environment.
fn dumps_environment(line: &str) -> bool {
    line.split(|c: char| "\"'`;|&(){}\n".contains(c))
        .any(|command| {
            let words: Vec<&str> = command
                .split_whitespace()
                .take_while(|word| !word.contains(['>', '<']))
                // `FOO=1 env` runs `env` as well.
                .skip_while(|word| word.contains('=') || PREFIXES.contains(word))
                .collect();
            let Some((program, rest)) = words.split_first() else {
                return false;
            };
            if is_dump(program, rest) {
                return true;
            }
            // Which of its words a wrapper runs depends on its options, so
            // each counts: `sudo -u x env`, `timeout 5 env`, `sh -c env`.
            let is_shell = SHELLS.contains(&base(program));
            (is_shell || WRAPPERS.contains(&base(program)))
                && (0..rest.len()).any(|at| {
                    let (program, rest) = (rest[at], &rest[at + 1..]);
                    // Only a shell has these built in.
                    (is_shell || matches!(base(program), "env" | "printenv"))
                        && is_dump(program, rest)
                })
        })
}

/// Whether `program`, run with `rest`, prints the whole environment.
fn is_dump(program: &str, rest: &[&str]) -> bool {
    match base(program) {
        "printenv" => true,
        // With anything else, `env` runs a program.
        "env" => rest
            .iter()
            .all(|word| word.starts_with('-') || word.contains('=')),
        "set" => rest.is_empty(),
        "export" | "declare" | "typeset" => rest
            .iter()
            .all(|word| matches!(*word, "-p" | "-x" | "-px" | "-xp")),
        _ => false,
    }
}

/// Words that run the command after them.
const PREFIXES: [&str; 6] = ["builtin", "exec", "then", "do", "else", "!"];

const SHELLS: [&str; 6] = ["sh", "bash", "zsh", "dash", "ksh", "fish"];

/// Programs that run the command among their words, here or elsewhere.
const WRAPPERS: [&str; 20] = [
    "sudo", "doas", "env", "command", "time", "timeout", "nice", "ionice", "nohup", "setsid",
    "stdbuf", "xargs", "watch", "ssh", "docker", "podman", "kubectl", "mise", "nix", "direnv",
];
