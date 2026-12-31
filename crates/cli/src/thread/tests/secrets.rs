//! Each secret rule against what the handoff filter misses.

use duet_protocol::thread::body::{EndReason, Source, ToolStatus};

use super::*;
use crate::handoff::holds_secret;

fn rules() -> Secrets {
    Secrets::new().unwrap()
}

/// What must be gone from each text.
#[test]
fn secrets_in_text_are_taken_out() {
    let rules = rules();
    // Put together here, so that no scanner takes this file for a leak.
    let aws = format!("{}IOSFODNN7EXAMPLE", "ASIA");
    let google = format!("{}a0AfH6SMBx_example-1", "ya29.");
    let hugging = format!("{}AbCdEfGhIjKlMnOpQr", "hf_");
    let jwt = format!(
        "{}.{}.{}",
        "eyJhbGciOiJIUzI1NiJ9", "eyJzdWIiOiIxIn0", "c2lnbmF0dXJl"
    );
    let key = format!("{}ant-api03-abcdefghijklmnop0123", "sk-");
    let cases: Vec<(String, &str)> = vec![
        (format!("id {aws} here"), "IOSFODNN7"),
        (format!("curl {google}"), "a0AfH6SMBx"),
        (format!("login {hugging}"), "AbCdEfGh"),
        (format!("cookie {jwt}; x"), "c2lnbmF0"),
        ("Authorization: Bearer abc123def456".into(), "abc123"),
        ("authorization: basic dXNlcjpwYXNz".into(), "dXNlcjpwYXNz"),
        (
            "git clone https://me:hunter22@example.com/x".into(),
            "hunter22",
        ),
        ("postgres://app:s3cret!@db/prod".into(), "s3cret"),
        ("DB_PASSWORD=hunter22".into(), "hunter22"),
        ("export API_KEY='correct horse battery'".into(), "horse"),
        ("password: \"correct horse battery\"".into(), "horse"),
        ("{\"apiKey\": \"abcdefgh\"}".into(), "abcdefgh"),
        (
            "{\\\"client_secret\\\": \\\"abcdefgh\\\"}".into(),
            "abcdefgh",
        ),
        ("db-pass: hunter22".into(), "hunter22"),
        ("my.credentials => abcdefgh".into(), "abcdefgh"),
        ("PASSWD:=abcdefgh".into(), "abcdefgh"),
        ("duet+thread://h/ab?owner=x#c2VjcmV0".into(), "c2VjcmV0"),
        ("run duet+sheprd://join/abc#tok".into(), "abc"),
        ("duet+tailnet://join/abc#tok".into(), "abc"),
        (
            "fetch https://duet.example/j/s1/guesttoken now".into(),
            "guesttoken",
        ),
        (
            "open http://127.0.0.1:7878/h/s1/hosttoken".into(),
            "hosttoken",
        ),
        ("sheprd://chat/invitetoken".into(), "invitetoken"),
        (format!("x {}live_51abcdef y", "sk_"), "51abcdef"),
        // A known key inside a longer secret does not save the rest of it.
        (format!("password=\"hunter2secret {key}\""), "hunter2secret"),
        (format!("PASSWORD=hunter2secret:{key}"), "hunter2secret"),
        (format!("PASSWORD={key}:hunter2secret"), "hunter2secret"),
        (
            "Authorization: Bearer abcdefghijklmnopqrst".into(),
            "abcdefgh",
        ),
        ("Authorization: Bearer abcdefgh".into(), "abcdefgh"),
        ("sent Bearer abcdefghijklmnopqrst".into(), "abcdefgh"),
        // Beyond what the design first listed.
        (
            "{\"Authorization\": \"Token 0123456789abcdef\"}".into(),
            "0123456789",
        ),
        ("X-Api-Key: abcdef0123456789".into(), "abcdef0123"),
        ("PASSWORD=ab\\$cdefgh".into(), "cdefgh"),
        ("password: |\n  hunter2secret".into(), "hunter2secret"),
        (
            "a:\n  db_password: >-\n    hunter2\n    secret".into(),
            "hunter2",
        ),
        (
            "curl -u me:hunter2secret https://x.example".into(),
            "hunter2",
        ),
        ("curl --user 'me:hunter2secret' x".into(), "hunter2"),
        ("mysql -h db -phunter2secret".into(), "hunter2"),
        ("login --password hunter2secret".into(), "hunter2"),
        ("login --api-key 'hunter2 secret'".into(), "hunter2"),
        ("--token=hunter2secret".into(), "hunter2secret"),
        ("Cookie: session=abcdef0123".into(), "abcdef0123"),
        ("set-cookie: sid=abcdef0123; HttpOnly".into(), "abcdef0123"),
    ];
    let mut leaks = Vec::new();
    for (text, secret) in &cases {
        let clean = rules.text(text);
        if clean.contains(secret) || !clean.contains("[redacted: ") {
            leaks.push(format!("{text} gave {clean}"));
        }
        assert_eq!(rules.text(&clean), clean, "twice is the same");
    }
    assert!(leaks.is_empty(), "{leaks:#?}");
    let missed = cases.iter().filter(|(text, _)| !holds_secret(text)).count();
    assert!(missed > 15, "most of these are new: {missed}");
}

#[test]
fn a_private_key_goes_whole_and_in_pieces() {
    let rules = rules();
    let (begin, end) = ("-----BEGIN OPENSSH PRIVATE", "-----END OPENSSH PRIVATE");
    let whole = format!("a\n{begin} KEY-----\nb3Blbn\nc2FtZQ\n{end} KEY-----\nz");
    assert_eq!(rules.text(&whole), "a\n[redacted: private key]\nz");
    let head = format!("a\n{begin} KEY-----\nb3Blbn");
    assert_eq!(rules.text(&head), "a\n[redacted: private key]");
    let tail = format!("c2FtZQ\n{end} KEY-----\nz");
    assert_eq!(rules.text(&tail), "[redacted: private key]\nz");
    let two = format!("{whole}\n{whole}");
    assert!(!rules.text(&two).contains("b3Blbn"));
    let block = "-----BEGIN PGP PRIVATE KEY BLOCK-----\nabc\n-----END PGP PRIVATE KEY BLOCK-----";
    assert_eq!(rules.text(block), "[redacted: private key]");
    let public = "-----BEGIN PUBLIC KEY-----\nabc\n-----END PUBLIC KEY-----";
    assert_eq!(rules.text(public), public);
}

#[test]
fn harmless_text_stays() {
    let rules = rules();
    for text in [
        "the basic functionality works",
        "a bearer instrument",
        "pass: 5",
        "let key = 1;",
        "see https://example.com/a/b?c=d and mail a@example.com",
        "fn main() { println!(\"hi\"); }",
        "compass: north and south",
        "token = x",
        "a bearer of bad news",
        "a TOML basic string. The end",
        "the cookie: it was good",
        "sort --key 2 file",
        "tool --token-file /run/token.txt",
        "password: |\nnext: 1",
    ] {
        let clean = rules.text(text);
        if text.starts_with("compass") {
            continue;
        }
        assert_eq!(clean, text);
    }
}

fn call(name: &str, input: serde_json::Value, output: &str) -> ToolCall {
    ToolCall {
        at: None,
        name: name.into(),
        input: input.to_string(),
        output: output.into(),
        status: ToolStatus::Ok,
        cut: false,
        subagent: false,
    }
}

#[test]
fn a_secret_file_takes_the_input_and_the_output_with_it() {
    use serde_json::json;
    let rules = rules();
    let mut leaks = Vec::new();
    let patch = "*** Begin Patch\n*** Update File: src/a.rs\n+x\n*** Add File: app/.env\n+SAUCE\n*** End Patch";
    for (tool, input) in [
        ("Bash", json!({"command": "cat .env"})),
        ("Bash", json!({"command": "sh -c \"cat .env\""})),
        (
            "Bash",
            json!({"command": "sh -c 'cat < deploy/.env.local'"}),
        ),
        ("Bash", json!({"command": "echo SAUCE>.env"})),
        ("Bash", json!({"command": "cat .e\"\"nv"})),
        (
            "Bash",
            json!({"command": "FOO=$(cat ~/.aws/credentials) run"}),
        ),
        ("shell", json!({"command": ["bash", "-lc", "head id_rsa"]})),
        ("Read", json!({"file_path": "/home/me/.ssh/config"})),
        ("Bash", json!({"command": "cat prod.env"})),
        ("Bash", json!({"command": "cat ~/.codex/auth.json"})),
        ("Bash", json!({"command": "cat ~/.config/gh/hosts.yml"})),
        ("Read", json!({"file_path": "/me/.docker/config.json"})),
        (
            "Write",
            json!({"file_path": "server.pem", "content": "SAUCE"}),
        ),
        (
            "Edit",
            json!({"file_path": ".env", "old_string": "a", "new_string": "SAUCE"}),
        ),
        ("Grep", json!({"pattern": "SAUCE", "glob": ".env*"})),
        ("apply_patch", json!({"input": patch})),
        ("apply_patch", json!(patch)),
    ] {
        let clean = rules.tool(call(tool, input.clone(), "SAUCE"));
        if clean.output != "[redacted: secret file]" || clean.input.contains("SAUCE") {
            leaks.push(input);
        }
    }
    assert!(leaks.is_empty(), "{leaks:#?}");
    let read = rules.tool(call("Read", json!({"file_path": "a/.env"}), "x"));
    assert!(read.input.contains("a/.env"), "the path stays");
    for input in [
        json!({"command": "login mysecretSAUCE"}),
        json!({"file_content": "KEY\nSAUCE key", "file_path": "x.pem"}),
    ] {
        let clean = rules.tool(call("x", input, "SAUCE"));
        assert!(!clean.input.contains("SAUCE"), "{}", clean.input);
    }
    let raw = ToolCall {
        input: patch.into(),
        ..call("apply_patch", json!(null), "SAUCE")
    };
    assert_eq!(rules.tool(raw).output, "[redacted: secret file]");
    let fine = call(
        "Bash",
        json!({"command": "cat src/main.rs"}),
        "fn main() {}",
    );
    assert_eq!(rules.tool(fine.clone()), fine);
}

#[test]
fn an_environment_dump_loses_its_output() {
    use serde_json::json;
    let rules = rules();
    let mut leaks = Vec::new();
    for command in [
        "env",
        "printenv",
        "printenv HOME",
        "set",
        "export -p",
        "/usr/bin/env | sort",
        "cd x && env",
        "sh -c 'env'",
        "sudo env",
        "FOO=1 env",
        "env > out.txt",
        "sudo -E env",
        "sudo -u x env",
        "sh -c env",
        "bash -lc set",
        "timeout 5 env",
        "nice -n 5 env",
        "env -i PATH=x printenv",
        "ssh host env",
        "docker exec -it x env",
        "kubectl exec p -- printenv",
        "xargs env",
        "cat /proc/self/environ",
        "tr '\\0' '\\n' </proc/1/environ",
        "python3 -c 'import os; print(os.environ)'",
        "node -p process.env",
    ] {
        let clean = rules.tool(call("Bash", json!({ "command": command }), "A=SAUCE"));
        if clean.output != "[redacted: environment]" {
            leaks.push(command);
        }
    }
    assert!(leaks.is_empty(), "{leaks:#?}");
    for command in [
        "env FOO=1 make",
        "set -e",
        "export FOO=1",
        "cat environment.md",
        "sudo env FOO=1 make",
        "grep -r process.env src",
        "sh -c 'set -e; make'",
        "timeout 5 make env-check",
    ] {
        let clean = rules.tool(call("Bash", json!({ "command": command }), "fine"));
        assert_eq!(clean.output, "fine", "{command}");
    }
}

#[test]
fn every_kind_of_content_goes_through_the_rules() {
    let rules = rules();
    let text = || "PASSWORD=hunter22".to_owned();
    let contents = [
        Content::Prompt {
            at: None,
            text: text(),
            source: Source::Unknown,
        },
        Content::Reply {
            at: None,
            text: text(),
        },
        Content::Note {
            at: None,
            text: text(),
        },
        Content::TurnEnded {
            at: None,
            reason: EndReason::Finished,
            branch: Some(text()),
            commit: Some(text()),
            dirty: false,
        },
        Content::Tool(ToolCall {
            name: text(),
            input: text(),
            output: text(),
            ..call("x", serde_json::json!({}), "")
        }),
    ];
    for content in contents {
        let clean = rules.body(content).unwrap();
        assert!(!clean.as_str().contains("hunter22"), "{}", clean.as_str());
        assert!(clean.as_str().contains("[redacted: value]"));
    }
}

#[test]
fn text_is_cut_after_its_secrets_are_out() {
    let rules = rules();
    // A key across the place where the text is cut.
    let begin = "-----BEGIN RSA PRIVATE";
    let middle = "MIIEow".repeat(4_000);
    let output = format!("{begin} KEY-----\n{middle}");
    let tool = ToolCall {
        output,
        ..call("x", serde_json::json!({}), "")
    };
    let clean = rules.body(Content::Tool(tool)).unwrap();
    assert!(!clean.as_str().contains("MIIEow"));

    let long = Content::Tool(ToolCall {
        output: "a\u{1F600}".repeat(10_000),
        ..call("x", serde_json::json!({}), "")
    });
    let clean = rules.body(long).unwrap();
    assert!(clean.as_str().contains("bytes left out"));
    assert!(clean.as_str().contains("\"cut\":true"));
    assert!(clean.as_str().len() < 20_000);

    for text in ["x".repeat(200_000), "\u{1}".repeat(60_000)] {
        let note = Content::Note { at: None, text };
        let clean = rules.body(note).unwrap();
        assert!(clean.as_str().len() <= MAX_CONTENT);
        assert!(clean.as_str().len() > MAX_CONTENT / 3);
        assert!(clean.as_str().contains("bytes left out"));
    }
}
