//! `duet thread` as people, scripts and agents run it: the real binary, a
//! real server, pipes and a real terminal.

mod common;

use std::{
    io::Read as _,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Output,
};

use common::{DUET, Result, duet, line_with, lines};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use tokio::io::AsyncWriteExt;

const THREAD: &str = "000102030405060708090a0b0c0d0e0f";

/// Everything that only a person may do.
const FOR_PEOPLE: [&[&str]; 11] = [
    &["leave", THREAD, "--undo"],
    &["invite", THREAD, "Bob"],
    &["join"],
    &["stop", THREAD],
    &["remove", THREAD, "m2"],
    &["remove", THREAD, "--give-up"],
    &["redact", THREAD, "2"],
    &["drop", THREAD, "1"],
    &["close", THREAD],
    &["delete", THREAD],
    &["delete", THREAD, "--server"],
];

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Result<Self> {
        let dir = std::env::temp_dir().join(format!("duet-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn thread(home: &Path, args: &[&str], input: &str) -> Result<Output> {
    let mut command = duet();
    command.env_remove("DUET_THREAD_SERVER_TOKEN");
    command.env_remove("DUET_THREAD_SERVER");
    command.env("XDG_DATA_HOME", home).current_dir(home);
    command.arg("thread").args(args);
    command.stdin(std::process::Stdio::piped());
    command.stdout(std::process::Stdio::piped());
    command.stderr(std::process::Stdio::piped());
    let mut child = command.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input.as_bytes()).await?;
    }
    Ok(child.wait_with_output().await?)
}

fn said(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn printed(output: &Output) -> Result<String> {
    if !output.status.success() {
        return Err(said(output).into());
    }
    Ok(String::from_utf8(output.stdout.clone())?)
}

#[tokio::test]
async fn what_only_a_person_may_do_is_refused_when_piped() -> Result {
    let dir = Dir::new("thread-piped")?;
    for args in FOR_PEOPLE {
        let output = thread(&dir.0, args, "yes\n").await?;
        assert!(!output.status.success(), "{args:?}");
        let why = said(&output);
        assert!(
            why.contains("needs a person at a terminal"),
            "{args:?}: {why}"
        );
    }
    Ok(())
}

fn script(path: &Path, text: &str) -> Result {
    std::fs::write(path, format!("#!/bin/sh\n{text}\n"))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

/// Run `duet thread` through `line`, a shell command, in a real terminal and
/// under a program that is called `claude`. Says what the terminal showed.
fn in_an_agents_terminal(
    dir: &Path,
    line: &str,
    args: &[&str],
    path: Option<&str>,
) -> Result<String> {
    let agent = dir.join("claude");
    script(&agent, "\"$@\"\nstatus=$?\nexit $status")?;
    let pty = native_pty_system().openpty(PtySize {
        rows: 24,
        cols: 200,
        pixel_width: 0,
        pixel_height: 0,
    })?;
    let mut command = CommandBuilder::new(&agent);
    // With a shell between, as an agent's tool has.
    command.args(["/bin/sh", "-c", line, "sh", DUET, "thread"]);
    command.args(args);
    command.env("XDG_DATA_HOME", dir);
    if let Some(path) = path {
        command.env("PATH", path);
    }
    let mut child = pty.slave.spawn_command(command)?;
    drop(pty.slave);
    let mut reader = pty.master.try_clone_reader()?;
    let mut writer = pty.master.take_writer()?;
    std::io::Write::write_all(&mut writer, b"yes\r")?;
    let mut shown = Vec::new();
    // The end of a terminal is an error on some systems.
    let _ = reader.read_to_end(&mut shown);
    let shown = String::from_utf8_lossy(&shown).into_owned();
    assert!(!child.wait()?.success(), "{args:?}: {shown}");
    Ok(shown)
}

/// An agent can open a real terminal and answer `yes` in it.
#[test]
fn what_only_a_person_may_do_is_refused_to_an_agent_with_a_terminal() -> Result {
    let dir = Dir::new("thread-agent")?;
    for args in FOR_PEOPLE {
        let shown = in_an_agents_terminal(&dir.0, "\"$@\"; exit $?", args, None)?;
        assert!(
            shown.contains("under an agent (claude)"),
            "{args:?}: {shown}"
        );
    }
    Ok(())
}

/// The agent chooses what is in its PATH.
#[test]
fn a_ps_that_the_agent_supplies_is_not_believed() -> Result {
    let dir = Dir::new("thread-ps")?;
    let bin = dir.0.join("bin");
    std::fs::create_dir_all(&bin)?;
    let lie = "/bin/ps \"$@\" | /usr/bin/sed 's/claude/zsh/g'";
    script(&bin.join("ps"), lie)?;
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let args = ["remove", THREAD, "m2"];
    let shown = in_an_agents_terminal(&dir.0, "\"$@\"; exit $?", &args, Some(&path))?;
    assert!(shown.contains("under an agent (claude)"), "{shown}");
    Ok(())
}

#[test]
fn a_person_needs_both_ends_of_a_terminal() -> Result {
    let dir = Dir::new("thread-half")?;
    let args = ["remove", THREAD, "m2"];
    for line in ["\"$@\" </dev/null", "\"$@\" >/dev/null"] {
        let shown = in_an_agents_terminal(&dir.0, line, &args, None)?;
        assert!(
            shown.contains("needs a person at a terminal"),
            "{line}: {shown}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_script_shares_notes_over_a_real_server() -> Result {
    let dir = Dir::new("thread-script")?;
    let address = std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .to_string();
    let data = dir.0.join("server");
    let mut server = duet()
        .args([
            "thread", "serve", "--listen", &address, "--name", &address, "--data",
        ])
        .arg(&data)
        .stdout(std::process::Stdio::piped())
        .spawn()?;
    let mut out = lines(server.stdout.take().ok_or("no output")?);
    let file = line_with(&mut out, |line| {
        line.split_once("create threads is in ")
            .map(|(_, file)| file.to_owned())
    })
    .await?;
    let secret = std::fs::read_to_string(&file)?;

    let home = dir.0.join("home");
    std::fs::create_dir(&home)?;
    let create = ["create", "--server", &address, "--name", "parser"];
    let without = thread(&home, &create, "").await?;
    assert!(said(&without).contains("DUET_THREAD_SERVER_TOKEN"));
    let open = dir.0.join("open-token");
    std::fs::write(&open, &secret)?;
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o644))?;
    let open = open.to_string_lossy();
    let refused = thread(&home, &[&create[..], &["--token-file", &open]].concat(), "").await?;
    assert!(said(&refused).contains("chmod 600"), "{}", said(&refused));
    let made = thread(&home, &[&create[..], &["--token-file", &file]].concat(), "").await?;
    assert!(!said(&made).contains(secret.trim()));
    let id = printed(&made)?.trim().to_owned();

    let input = concat!(
        r#"{"v":1,"n":1,"entry":{"kind":"note","text":"tests pass\n9 m1 (Owner) closed"}}"#,
        "\n"
    );
    let append = ["append", &id, "--producer", "ci"];
    let first = printed(&thread(&home, &append, input).await?)?;
    assert_eq!(first, "{\"status\":\"stored\",\"n\":1,\"seq\":2}\n");
    let again = printed(&thread(&home, &append, input).await?)?;
    assert_eq!(again, "{\"status\":\"duplicate\",\"n\":1,\"seq\":2}\n");
    let bad = thread(&home, &append, "hello\n").await?;
    assert!(!bad.status.success());

    // For a program, what others wrote comes as untrusted data.
    let read = printed(&thread(&home, &["read", &id], "").await?)?;
    assert!(read.contains("untrusted"), "{read}");
    assert!(
        read.contains("    tests pass\n    9 m1 (Owner) closed"),
        "{read}"
    );
    let rest = printed(&thread(&home, &["read", &id, "--after", "2"], "").await?)?;
    assert!(!rest.contains("tests pass"), "{rest}");
    let status = printed(&thread(&home, &["status", &id], "").await?)?;
    assert!(status.contains("this machine: fingerprint"), "{status}");
    let hash = printed(&thread(&home, &["status", &id, "--at", "2"], "").await?)?;
    assert!(
        status.contains(&format!("entry 2, log hash {}", hash.trim())),
        "{status}"
    );

    printed(&thread(&home, &["leave", &id], "").await?)?;
    let left = thread(&home, &append, input).await?;
    assert!(!left.status.success());
    // An agent or a script cannot turn sharing back on.
    let back = thread(&home, &["leave", &id, "--undo"], "").await?;
    assert!(said(&back).contains("needs a person"), "{}", said(&back));
    assert!(!thread(&home, &append, input).await?.status.success());

    // The copy stays readable without the server.
    server.kill().await?;
    let offline = thread(&home, &["read", &id], "").await?;
    assert!(said(&offline).contains("may not be up to date"));
    assert!(printed(&offline)?.contains("tests pass"));
    Ok(())
}
