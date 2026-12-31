//! What a handoff never carries: files that look like secrets by their
//! name (code access's rule, `duet_protocol::code::is_secret_path`), or by
//! a key on any line of their patch.
//!
//! This is a backstop, not a guarantee: ignored files are never read at
//! all, and the person reviews the summary before anything is sent.

/// Key prefixes, as their issuers write them: GitHub, GitLab, Slack,
/// Anthropic, OpenAI, Stripe, Google.
pub(crate) const KEY_PREFIXES: [&str; 19] = [
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "xoxa-",
    "xoxb-",
    "xoxp-",
    "xoxr-",
    "xoxs-",
    "sk-ant-",
    "sk-proj-",
    "sk-svcacct-",
    "sk_live_",
    "rk_live_",
    "sk_test_",
    "AIza",
];

/// Words only secrets sit next to, in any case: `AWS_SECRET_ACCESS_KEY=`,
/// and every armored private key (`-----BEGIN RSA PRIVATE KEY-----`,
/// `-----BEGIN PGP PRIVATE KEY BLOCK-----`, ...).
const WORDS: [&str; 3] = [
    "aws_secret_access_key",
    "private key-----",
    "private key block",
];

/// Whether a path (as git writes it, quoted) names a file that holds
/// secrets: the rule code access uses too (`duet_protocol::code`), so a
/// handoff never carries a file a guest could not read.
pub(crate) fn is_secret_path(path: &str) -> bool {
    duet_protocol::code::is_secret_path(&unquoted(path))
}

/// A path as git quotes it (`core.quotepath`: `caf\303\251`), as it is.
/// git quotes any path with a backslash, so an unquoted one has none.
pub(crate) fn unquoted(path: &str) -> String {
    let mut bytes = Vec::with_capacity(path.len());
    let mut rest = path.trim_matches('"').as_bytes();
    while let Some((&byte, after)) = rest.split_first() {
        rest = after;
        if byte != b'\\' {
            bytes.push(byte);
            continue;
        }
        let octal = rest
            .get(..3)
            .filter(|digits| digits.iter().all(|d| (b'0'..=b'7').contains(d)));
        if let Some(digits) = octal {
            let value = digits.iter().fold(0u32, |n, d| n * 8 + u32::from(d - b'0'));
            bytes.push(u8::try_from(value).unwrap_or(b'?'));
            rest = &rest[3..];
            continue;
        }
        let Some((&escaped, after)) = rest.split_first() else {
            bytes.push(byte);
            break;
        };
        rest = after;
        bytes.push(match escaped {
            b'n' => b'\n',
            b't' => b'\t',
            b'r' => b'\r',
            b'a' => 7,
            b'b' => 8,
            b'f' => 12,
            b'v' => 11,
            other => other,
        });
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Whether any line of a patch holds something that looks like a key:
/// added, removed (an unpushed key the host deleted since), or context.
pub(crate) fn holds_secret(patch: &str) -> bool {
    patch.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        KEY_PREFIXES.iter().any(|prefix| line.contains(prefix))
            || WORDS.iter().any(|word| lower.contains(word))
            || has_token(line, "AKIA", 16, |b| {
                b.is_ascii_uppercase() || b.is_ascii_digit()
            })
            || has_token(line, "npm_", 36, u8::is_ascii_alphanumeric)
    })
}

/// `prefix` then `len` bytes that are all `allowed`: an AWS access key id
/// (`AKIA` and 16 upper-case letters or digits), or an npm token, which
/// `$npm_package_version` and the like are not.
fn has_token(line: &str, prefix: &str, len: usize, allowed: fn(&u8) -> bool) -> bool {
    line.match_indices(prefix).any(|(at, _)| {
        line.as_bytes()
            .get(at + prefix.len()..at + prefix.len() + len)
            .is_some_and(|rest| rest.iter().all(allowed))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_files_are_known_by_name() {
        for path in [
            ".env",
            ".env.example",
            "app/.env.local",
            "deploy/server.pem",
            "certs/tls.key",
            "config/credentials.json",
            ".npmrc",
            ".git-credentials",
            "k8s/kubeconfig",
            "AuthKey_ABC.p8",
            // Code access refuses these (#18), so a handoff does too.
            "infra/terraform.tfstate",
            "token.json",
            "home/.ssh/config",
            ".htpasswd",
            "\"we\\303\\251ird/.env\"",
            // Quoted by git: only unquoted does the closing quote not
            // hide the extension.
            "\"caf\\303\\251/server.pem\"",
            "\"d\\tir/id_rsa.key\"",
        ] {
            assert!(is_secret_path(path), "{path}");
        }
        for path in [
            "src/main.rs",
            "id_ed25519.pub",
            "docs/design.md",
            "Cargo.toml",
        ] {
            assert!(!is_secret_path(path), "{path}");
        }
        assert_eq!(unquoted("caf\\303\\251/a\\tb"), "caf\u{e9}/a\tb");
        assert_eq!(unquoted("plain/path.rs"), "plain/path.rs");
    }

    #[test]
    fn keys_are_found_on_any_line() {
        assert!(holds_secret("+token = \"ghp_abcdef\"\n"));
        assert!(holds_secret("+-----BEGIN OPENSSH PRIVATE KEY-----\n"));
        assert!(holds_secret("+AWS_KEY=AKIAIOSFODNN7EXAMPLE\n"));
        assert!(holds_secret("-token = \"ghp_abcdef\"\n"));
        assert!(holds_secret(" context sk-ant-x\n"));
        assert!(!holds_secret("+let akia = AKIA_short;\n fn main() {}\n"));
        for line in [
            "+export AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY\n",
            "+-----BEGIN PGP PRIVATE KEY BLOCK-----\n",
            "+-----BEGIN RSA PRIVATE KEY-----\n",
            "+OPENAI_API_KEY=sk-proj-abc123def456\n",
            "+STRIPE_KEY=sk_live_51abcdef\n",
            "+//registry.npmjs.org/:_authToken=npm_abcdefghijklmnopqrstuvwxyz0123456789\n",
            "+SLACK=xoxs-1-2\n",
        ] {
            assert!(holds_secret(line), "{line}");
        }
        assert!(!holds_secret("+-----BEGIN PUBLIC KEY-----\n"));
        assert!(!holds_secret(
            "+echo $npm_package_version $npm_config_cache\n"
        ));
    }
}
