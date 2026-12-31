//! Taking recognised secrets out of what is shared (`docs/threads.md`,
//! "Consent and secrets"), before anything is stored or sent.
//!
//! Nobody reviews an entry before teammates and their agents read it, so the
//! rules are loose on purpose: a false match costs a detail, a missed one a
//! key. They still miss secrets with no telling name or shape.

mod tool;

use duet_protocol::thread::{
    body::{Content, ToolCall},
    limits::MAX_CONTENT,
};
use regex::{Captures, Regex};

use crate::handoff::KEY_PREFIXES;

/// The most of a tool's input and output that is shared, in bytes.
const MAX_INPUT: usize = 8 << 10;
const MAX_OUTPUT: usize = 16 << 10;

/// A body that went through [`Secrets`], as JSON: the only kind that can be
/// recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CleanBody(String);

impl CleanBody {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    #[cfg(test)]
    pub(crate) fn unchecked(json: &str) -> Self {
        Self(json.into())
    }
}

/// The rules for text, compiled.
pub(crate) struct Secrets {
    armor: Regex,
    armor_end: Regex,
    links: Regex,
    url: Regex,
    keys: Regex,
    jwt: Regex,
    bearer: Regex,
    authorization: Regex,
    cookie: Regex,
    login: Regex,
    mysql: Regex,
    flag: Regex,
    block: Regex,
    assignment: Regex,
    marker: Regex,
}

/// Parts of names that say a secret follows.
const TELLING: &str = "key|token|secret|password|passwd|credential";

/// A value after such a name: in quotes, also inside a JSON string, or bare.
/// What another rule left in the middle of it does not end a bare one.
const VALUE: &str = concat!(
    r#"("(?:[^"\\]|\\.){6,}"?|'[^']{6,}'?|\\+"[^"]{6,}"?"#,
    r#"|(?:[^\s"'\\\[]|\\[^\s"'\\nrt]|\[)*(?:\[redacted: [a-z ]+\](?:[^\s"'\\\[]|\\[^\s"'\\nrt])*)+"#,
    r#"|(?:[^\s"'\\]|\\[^\s"'\\nrt]){6,})"#,
);

/// The longest word after "bearer" or "basic" that is taken for prose.
const MAX_WORD: usize = 15;

fn redacted(kind: &str) -> String {
    format!("[redacted: {kind}]")
}

impl Secrets {
    pub(crate) fn new() -> anyhow::Result<Self> {
        let prefixes: Vec<String> = KEY_PREFIXES.iter().map(|p| regex::escape(p)).collect();
        Ok(Self {
            // From the first line of the armor to its last, or to the end.
            armor: Regex::new(
                r"(?is)-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----|\z)",
            )?,
            armor_end: Regex::new(r"(?is)\A.*-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----")?,
            links: Regex::new(
                r#"(?i)duet\+[a-z]+://[^\s"'<>`]+|sheprd[+a-z]*://[^\s"'<>`]+|https?://[^\s"'<>`]*/[jh]/[\w-]+/[^\s"'<>`]+"#,
            )?,
            url: Regex::new(r#"://[^\s/"'<>`]+@"#)?,
            keys: Regex::new(&format!(
                r"(?:{})[A-Za-z0-9_\-]*|(?:AKIA|ASIA)[A-Z0-9]{{16}}|ya29\.[A-Za-z0-9_\-.]+|hf_[A-Za-z0-9]{{10,}}|npm_[A-Za-z0-9]{{36}}",
                prefixes.join("|")
            ))?,
            jwt: Regex::new(r"\beyJ[A-Za-z0-9_\-]{8,}(?:\.[A-Za-z0-9_\-]*)*")?,
            bearer: Regex::new(r"(?i)\b(bearer|basic)([ \t]+)([A-Za-z0-9+/=._~\-]{6,})")?,
            // The header, with any scheme or none.
            authorization: Regex::new(
                r#"(?i)(\bauthorization\\*["']?\s*[:=]\s*\\*["']?(?:[a-z][\w\-]*[ \t]+)?)([^\s"'\\,;\[]{6,})"#,
            )?,
            cookie: Regex::new(
                r#"(?i)(\b(?:set-)?cookie\\*["']?\s*[:=]\s*\\*["']?)([^\s=;,"'\\\[]+=[^\r\n"'\\]+)"#,
            )?,
            login: Regex::new(
                r#"((?:^|\s)(?:-u|--user)[ \t=]*\\*["']?[^\s:"'\\]+:)([^\s"'\\\[]{6,})"#,
            )?,
            mysql: Regex::new(
                r#"(\b(?:mysql|mariadb)[\w\-]*\b[^\n|;&]*?\s-p\\*["']?)([^\s"'\\\[]{6,})"#,
            )?,
            flag: Regex::new(&format!(
                r"(?i)((?:^|[\s\x22'])--?([\w\-]*(?:{TELLING})[\w\-]*|[\w\-]*pass))([ \t]+){VALUE}"
            ))?,
            // `password: |` and the lines set in below it.
            block: Regex::new(&format!(
                r"(?im)^([ \t]*)([\w.\-]*(?:{TELLING})[\w.\-]*|[\w.\-]*pass)(\x22?:[ \t]*[|>][+\-0-9]*[ \t]*\n)((?:[ \t]+[^\n]*(?:\n|\z)|[ \t]*\n)+)"
            ))?,
            assignment: Regex::new(&format!(
                // What closes the name, and what assigns: shell, JSON (also
                // inside a JSON string) or YAML.
                r"(?i)([\w.\-]*(?:{TELLING})[\w.\-]*|[\w.\-]*pass)(\\*[\x22']?\s*(?:=>|:=|=|:)[ \t]*){VALUE}"
            ))?,
            marker: Regex::new(r"\A\[redacted:(?: [a-z ]+\])?\z")?,
        })
    }

    /// `text` without the secrets that can be recognised in text alone.
    pub(crate) fn text(&self, text: &str) -> String {
        let key = redacted("private key");
        let text = self.armor.replace_all(text, key.as_str());
        // A piece can begin inside a key.
        let text = self.armor_end.replace(&text, key.as_str());
        let text = self.links.replace_all(&text, redacted("duet link"));
        let url = format!("://{}@", redacted("credentials"));
        let text = self.url.replace_all(&text, url.as_str());
        let text = self.keys.replace_all(&text, redacted("key"));
        let text = self.jwt.replace_all(&text, redacted("token"));
        let after = |kind: &str| format!("${{1}}{}", redacted(kind));
        let before = text;
        let text = self
            .authorization
            .replace_all(&before, |found: &Captures<'_>| {
                let rest = found.get(0).map_or("", |all| &before[all.end()..]);
                // What looks like the value is the scheme, and its value is out.
                let is_scheme = found[2].bytes().all(|b| b.is_ascii_alphabetic());
                if is_scheme && rest.trim_start().starts_with("[redacted:") {
                    return found[0].to_owned();
                }
                format!("{}{}", &found[1], redacted("token"))
            });
        let text = self.bearer.replace_all(&text, |found: &Captures<'_>| {
            let (scheme, value) = (&found[1], &found[3]);
            // "Basic functionality" is prose.
            let word = value.trim_end_matches('.');
            if word.len() <= MAX_WORD && word.bytes().all(|b| b.is_ascii_lowercase()) {
                return found[0].to_owned();
            }
            format!("{scheme}{}{}", &found[2], redacted("token"))
        });
        let text = self.cookie.replace_all(&text, after("cookie"));
        let text = self.login.replace_all(&text, after("value"));
        let text = self.mysql.replace_all(&text, after("value"));
        let text = self.block.replace_all(&text, |found: &Captures<'_>| {
            block_without_value(&found[1], &found[2], &found[3], &found[4])
        });
        let text = self.flag.replace_all(&text, |found: &Captures<'_>| {
            let name = found[2].to_ascii_lowercase();
            // `--token-file PATH` says where, not what.
            if ["file", "path", "dir"]
                .iter()
                .any(|end| name.ends_with(end))
            {
                return found[0].to_owned();
            }
            format!("{}{}{}", &found[1], &found[3], self.value(&found[4]))
        });
        self.assignment
            .replace_all(&text, |found: &Captures<'_>| {
                format!("{}{}{}", &found[1], &found[2], self.value(&found[3]))
            })
            .into_owned()
    }

    /// A value without what is in it, but with its quotes. One that is
    /// nothing but another rule's marker keeps that, which says more.
    fn value(&self, value: &str) -> String {
        let is_quote = |c: char| matches!(c, '"' | '\'' | '\\');
        if self.marker.is_match(value.trim_matches(is_quote)) {
            return value.to_owned();
        }
        let quote: String = value.chars().take_while(|c| is_quote(*c)).collect();
        // A bare value can begin with an escaped character.
        let quote = if quote.contains(['"', '\'']) {
            quote
        } else {
            String::new()
        };
        format!("{quote}{}{quote}", redacted("value"))
    }

    /// A body to record: every field without its secrets, and only then cut
    /// to what one entry holds.
    pub(crate) fn body(&self, content: Content) -> anyhow::Result<CleanBody> {
        let mut content = self.content(content);
        let mut most = MAX_CONTENT;
        loop {
            let json = serde_json::to_string(&content)?;
            if json.len() <= MAX_CONTENT {
                return Ok(CleanBody(json));
            }
            anyhow::ensure!(most > 64, "an entry cannot be made short enough");
            // Control characters take more room in JSON than in the text.
            most = most / 4 * 3;
            cut(&mut content, most);
        }
    }

    fn content(&self, content: Content) -> Content {
        match content {
            Content::Prompt { at, text, source } => Content::Prompt {
                at,
                text: self.text(&text),
                source,
            },
            Content::Reply { at, text } => Content::Reply {
                at,
                text: self.text(&text),
            },
            Content::Note { at, text } => Content::Note {
                at,
                text: self.text(&text),
            },
            Content::Tool(call) => {
                let call = self.tool(call);
                let (input, cut_input) = clip(&call.input, MAX_INPUT);
                let (output, cut_output) = clip(&call.output, MAX_OUTPUT);
                Content::Tool(ToolCall {
                    input,
                    output,
                    cut: call.cut || cut_input || cut_output,
                    ..call
                })
            },
            Content::TurnEnded {
                at,
                reason,
                branch,
                commit,
                dirty,
            } => Content::TurnEnded {
                at,
                reason,
                branch: branch.map(|branch| self.text(&branch)),
                commit: commit.map(|commit| self.text(&commit)),
                dirty,
            },
            other @ (Content::Gap { .. } | Content::Unknown) => other,
        }
    }
}

/// A YAML block without the lines that belong to it, which are those set in
/// further than its name.
fn block_without_value(indent: &str, name: &str, opens: &str, lines: &str) -> String {
    let is_inside = |line: &&str| {
        let text = line.trim_start_matches([' ', '\t']);
        text.trim().is_empty() || line.len() - text.len() > indent.len()
    };
    let inside: usize = lines
        .split_inclusive('\n')
        .take_while(is_inside)
        .map(str::len)
        .sum();
    let (value, rest) = lines.split_at(inside);
    if value.trim().is_empty() {
        return format!("{indent}{name}{opens}{lines}");
    }
    let end = if value.ends_with('\n') { "\n" } else { "" };
    format!(
        "{indent}{name}{opens}{indent}  {}{end}{rest}",
        redacted("value")
    )
}

fn cut(content: &mut Content, most: usize) {
    match content {
        Content::Prompt { text, .. } | Content::Reply { text, .. } | Content::Note { text, .. } => {
            *text = clip(text, most).0;
        },
        Content::Tool(call) => {
            call.input = clip(&call.input, most / 3).0;
            call.output = clip(&call.output, most / 3 * 2).0;
            call.name = clip(&call.name, 200).0;
            call.cut = true;
        },
        Content::TurnEnded { branch, commit, .. } => {
            for text in [branch, commit].into_iter().flatten() {
                *text = clip(text, most / 2).0;
            }
        },
        Content::Gap { .. } | Content::Unknown => {},
    }
}

/// The head and tail of `text` with a note between them, if it is longer
/// than `most` bytes.
fn clip(text: &str, most: usize) -> (String, bool) {
    if text.len() <= most {
        return (text.to_owned(), false);
    }
    let half = most.saturating_sub(60) / 2;
    let head = text.floor_char_boundary(half);
    let tail = text.ceil_char_boundary(text.len() - half);
    let left_out = tail - head;
    let clipped = format!(
        "{}\n[... {left_out} bytes left out ...]\n{}",
        &text[..head],
        &text[tail..]
    );
    (clipped, true)
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "a test that cannot go on has failed")]
#[path = "tests/secrets.rs"]
mod tests;
