//! `duet thread ...`

use std::{
    io::{IsTerminal, Write as _},
    os::unix::fs::PermissionsExt,
    path::Path,
    time::Duration,
};

use anyhow::{Context, bail};
use duet_protocol::{
    injection::untrusted_block,
    thread::{MemberId, ThreadId, address::ServerName, body::CreatedBody, wire::ProblemCode},
};
use duet_relay::thread::{Clock, Config, Limits, Server, new_creation_token};
use secrecy::{ExposeSecret, SecretString};

use super::{
    append::Script,
    args::{ServeArgs, ThreadArgs, ThreadCommand},
    flows,
    home::Home,
    link::Link,
    remote::{Remote, RemoteError},
    replica::Replica,
    secrets::Secrets,
    show,
    sync::Session,
    terminal::Person,
};

const TOKEN: &str = "DUET_THREAD_SERVER_TOKEN";

/// Entries read from disk at once.
const PAGE: usize = 200;

/// How many of the last entries `watch` begins with.
const BEGIN: u64 = 50;

/// Between two tries of `watch` to connect.
const RETRY: Duration = Duration::from_secs(5);

/// Say something that is not the command's output.
macro_rules! say {
    ($($arg:tt)*) => { writeln!(std::io::stderr(), $($arg)*)? };
}

pub(crate) async fn run(args: ThreadArgs) -> anyhow::Result<()> {
    let clock = Clock::system();
    match args.command {
        ThreadCommand::Serve(args) => serve(args, clock).await,
        ThreadCommand::Token { name, data } => {
            let file = new_creation_token(&data, &name)?;
            println!("The token is in {}", file.display());
            Ok(())
        },
        command => {
            let cli = Cli {
                home: Home::open()?,
                clock,
            };
            cli.run(command).await
        },
    }
}

async fn serve(args: ServeArgs, clock: Clock) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(&args.listen)
        .await
        .with_context(|| format!("could not listen on {}", args.listen))?;
    let config = Config {
        names: args.names.clone(),
        client_ip_header: args.client_ip_header,
        limits: Limits::default(),
        clock,
    };
    let (server, token) = Server::open(&args.data, config)?;
    println!("thread server on {}", listener.local_addr()?);
    for name in &args.names {
        println!("  dialled as {}", name.http_base());
    }
    if args.names.iter().any(|name| !name.is_loopback()) {
        println!("  members connect over https: put a proxy with a certificate in front of it");
    }
    if let Some(file) = token {
        println!("  a token to create threads is in {}", file.display());
    }
    server.serve(listener).await?;
    Ok(())
}

struct Cli {
    home: Home,
    clock: Clock,
}

impl Cli {
    async fn run(&self, command: ThreadCommand) -> anyhow::Result<()> {
        match command {
            ThreadCommand::Serve(_) | ThreadCommand::Token { .. } => Ok(()),
            ThreadCommand::Create {
                server,
                token_file,
                name,
                ttl_days,
            } => {
                self.create(&server, token_file.as_deref(), name, ttl_days)
                    .await
            },
            ThreadCommand::Invite { thread, name } => self.invite(thread, &name).await,
            ThreadCommand::Join => self.join().await,
            ThreadCommand::Append { thread, producer } => self.append(thread, &producer).await,
            ThreadCommand::Read {
                thread,
                after,
                max_bytes,
            } => self.read(thread, after, max_bytes).await,
            ThreadCommand::Watch { thread, json } => self.watch(thread, json).await,
            ThreadCommand::Status { thread, at } => self.status(thread, at).await,
            ThreadCommand::Stop { thread } => self.stop(thread).await,
            ThreadCommand::Leave { thread, undo } => self.leave(thread, undo),
            ThreadCommand::Remove {
                thread,
                member,
                give_up,
            } => match member {
                Some(member) if !give_up => self.remove(thread, member).await,
                _ => self.give_up(thread),
            },
            ThreadCommand::Redact { thread, seq } => self.redact(thread, seq).await,
            ThreadCommand::Drop { thread, item } => self.drop_stopped(thread, item),
            ThreadCommand::Close { thread } => self.close(thread).await,
            ThreadCommand::Delete { thread, server } => self.delete(thread, server).await,
        }
    }

    async fn create(
        &self,
        server: &ServerName,
        token_file: Option<&Path>,
        label: Option<String>,
        ttl_days: u64,
    ) -> anyhow::Result<()> {
        let token = creation_token(token_file)?;
        let label = match label {
            Some(label) => label,
            None => std::env::current_dir()?.file_name().map_or_else(
                || "thread".into(),
                |name| name.to_string_lossy().into_owned(),
            ),
        };
        let secrets = Secrets::new()?;
        let body = CreatedBody {
            label: short_name(&secrets, &label)?,
            name: crate::person::name()
                .await
                .unwrap_or_else(|| "owner".into()),
        };
        if let Some(warning) = self.home.room()? {
            say!("{warning}");
        }
        let life = ttl_days * 86_400;
        let replica = flows::create(&self.home, server, &token, &body, life, &self.clock).await?;
        println!("{}", replica.thread());
        say!(
            "Thread \"{}\" ends in {ttl_days} days, however busy it is. Invite someone with \
             `duet thread invite {} NAME`",
            body.label,
            replica.thread()
        );
        Ok(())
    }

    async fn invite(&self, thread: ThreadId, name: &str) -> anyhow::Result<()> {
        let person = Person::here("inviting someone")?;
        let (mut replica, remote) = self.open_owned(thread)?;
        let name = short_name(&Secrets::new()?, name)?;
        person.confirm(&format!(
            "Invite {name}? They can read everything in this thread, from its start, and write."
        ))?;
        self.invite_now(&mut replica, &remote, &name).await?;
        self.after_sync(&mut replica, Some(&person)).await
    }

    async fn invite_now(
        &self,
        replica: &mut Replica,
        remote: &Remote,
        name: &str,
    ) -> anyhow::Result<()> {
        let thread = replica.thread();
        let mut session = Session::open(replica, remote, &self.clock).await?;
        let (member, link) = session.invite(name, self.clock.now()).await?;
        session.close().await;
        let file = self.home.write_invite(thread, member, &link)?;
        println!("The invite for {member} ({name}) is in {}", file.display());
        println!(
            "Send it to them over a channel you trust, then delete the file. It works once, for \
             24 hours at most. They paste it into `duet thread join`."
        );
        Ok(())
    }

    async fn join(&self) -> anyhow::Result<()> {
        let person = Person::here("joining a thread")?;
        let link = person.secret("Paste the invite link (it is not shown):")?;
        let link = Link::parse(link.expose_secret())?;
        person.confirm(&format!(
            "Join thread {} on {}? A copy of everything in it is kept on this machine.",
            link.thread, link.server
        ))?;
        if let Some(warning) = self.home.room()? {
            println!("{warning}");
        }
        let replica = flows::join(&self.home, &link, &self.clock).await?;
        let meta = replica.meta()?;
        let left = meta.ends_at().saturating_sub(self.clock.now());
        println!(
            "Joined \"{}\" as {}. It ends in {}.",
            flows::clean(&replica.label()?.unwrap_or_default()),
            meta.me,
            show::distance(left)
        );
        if let Some((_, Some(fingerprint))) = flows::members(&replica)?
            .into_iter()
            .find(|(id, _)| *id == meta.me)
        {
            println!("Your fingerprint, for the owner to compare: {fingerprint}");
        }
        Ok(())
    }

    async fn append(&self, thread: ThreadId, producer: &str) -> anyhow::Result<()> {
        let (mut replica, remote) = self.open(thread)?;
        let secrets = Secrets::new()?;
        let mut script = Script {
            replica: &mut replica,
            remote: &remote,
            clock: &self.clock,
            secrets: &secrets,
            source: format!("script:{producer}"),
        };
        let input = tokio::io::BufReader::new(tokio::io::stdin());
        let all = script.run(input, &mut std::io::stdout()).await?;
        if !all {
            bail!("not every record is in the thread");
        }
        Ok(())
    }

    async fn read(
        &self,
        thread: ThreadId,
        after: u64,
        max_bytes: Option<usize>,
    ) -> anyhow::Result<()> {
        let mut replica = self.up_to_date(thread).await?;
        let now = self.clock.now();
        let names = replica.names()?;
        let (mut text, mut last) = (String::new(), after);
        let most = max_bytes.unwrap_or(usize::MAX);
        'pages: loop {
            let page = replica.entries(last, PAGE)?;
            if page.is_empty() {
                break;
            }
            for shown in &page {
                let entry = show::entry(shown, &names, now);
                if text.len() + entry.len() > most {
                    break 'pages;
                }
                text.push_str(&entry);
                last = shown.seq;
            }
        }
        let mut out = std::io::stdout().lock();
        if out.is_terminal() {
            out.write_all(text.as_bytes())?;
        } else {
            writeln!(out, "{}", untrusted_block("thread", text.trim_end()))?;
        }
        let newest = replica.state().seq();
        if last < newest {
            say!("{} more entries: go on with --after {last}", newest - last);
        }
        drop(out);
        self.after_sync(&mut replica, None).await
    }

    async fn watch(&self, thread: ThreadId, json: bool) -> anyhow::Result<()> {
        let person = Person::here("hearing who joined").ok();
        let (mut replica, remote) = self.open(thread)?;
        let mut printed = replica.state().seq().saturating_sub(BEGIN);
        self.print_after(&replica, &mut printed, json)?;
        loop {
            let error = match Session::open(&mut replica, &remote, &self.clock).await {
                Ok(mut session) => loop {
                    if let Err(error) = session.step().await {
                        break error;
                    }
                    self.print_after(session.replica, &mut printed, json)?;
                    self.greet(session.replica, person.as_ref())?;
                },
                Err(error) => error,
            };
            self.print_after(&replica, &mut printed, json)?;
            let refused = error
                .downcast_ref::<RemoteError>()
                .and_then(RemoteError::code);
            let is_final = matches!(
                refused,
                Some(
                    ProblemCode::Unauthorized
                        | ProblemCode::NoThread
                        | ProblemCode::Ended
                        | ProblemCode::Version
                        | ProblemCode::WrongServer
                )
            );
            if is_final || replica.meta()?.blocked(self.clock.now()).is_some() {
                return Err(error);
            }
            say!("not connected: {error:#}. Trying again");
            tokio::time::sleep(RETRY).await;
        }
    }

    fn print_after(&self, replica: &Replica, printed: &mut u64, json: bool) -> anyhow::Result<()> {
        let mut out = std::io::stdout().lock();
        loop {
            let page = replica.entries(*printed, PAGE)?;
            if page.is_empty() {
                return Ok(());
            }
            let names = replica.names()?;
            for shown in &page {
                if json {
                    writeln!(out, "{}", show::json(shown, &names)?)?;
                    continue;
                }
                let text = show::entry(shown, &names, self.clock.now());
                if out.is_terminal() {
                    out.write_all(text.as_bytes())?;
                } else {
                    writeln!(out, "{}", untrusted_block("thread", text.trim_end()))?;
                }
            }
            out.flush()?;
            *printed = page.last().map_or(*printed, |shown| shown.seq);
        }
    }

    async fn stop(&self, thread: ThreadId) -> anyhow::Result<()> {
        let person = Person::here("ending a teammate's turn")?;
        let (mut replica, remote) = self.open(thread)?;
        let mut session = Session::open(&mut replica, &remote, &self.clock).await?;
        session.until(Session::is_current).await?;
        let turn = session.turn;
        let names = session.replica.names()?;
        let whose = match turn.holder {
            Some(holder) => format!("End the turn of {}?", show::who(&names, holder.member)),
            None => "Nobody has the turn. End work that goes on without one?".into(),
        };
        person.confirm(&whose)?;
        // The connection may have gone while the question was open.
        session.close().await;
        let mut session = Session::open(&mut replica, &remote, &self.clock).await?;
        let ended = session.stop(turn.number).await?;
        session.close().await;
        if !ended {
            bail!("someone else has the turn by now, so nothing was ended");
        }
        println!("The turn is over. Their agent stops at its next tool call.");
        Ok(())
    }

    fn leave(&self, thread: ThreadId, undo: bool) -> anyhow::Result<()> {
        if undo {
            // Anyone may stop sharing here, and only a person starts it.
            let person = Person::here("sharing with a thread again")?;
            let mut replica = self.home.replica(thread)?;
            person.confirm("Follow the thread again? What waits here is sent to it.")?;
            replica.set_away(false)?;
            println!("This machine follows the thread again.");
            return Ok(());
        }
        let mut replica = self.home.replica(thread)?;
        replica.set_away(true)?;
        println!("This machine shares and fetches nothing more for the thread. Its copy stays.");
        if replica.meta()?.me != MemberId::OWNER {
            println!(
                "The others are not told, and new keys still go to this machine until the owner \
                 removes it."
            );
        }
        let unsent = replica.unsent()?;
        if unsent > 0 {
            println!("{unsent} entries were not sent, and stay here.");
        }
        Ok(())
    }

    async fn remove(&self, thread: ThreadId, member: MemberId) -> anyhow::Result<()> {
        let person = Person::here("removing someone")?;
        let (_, remote) = self.open_owned(thread)?;
        // Whoever is not in this copy when the removal is queued counts as
        // late, however long ago they joined. So it is brought up to date,
        // but no server may put the question off for ever.
        let mut replica = self.synced(thread, Some(flows::BEFORE_REMOVAL)).await?;
        let names = replica.names()?;
        person.confirm(&format!(
            "Remove {}? They keep what they have read. Every open invite is cancelled too, \
             whoever still joins with one is out as well, and this machine shares nothing until \
             the removal is in the log.",
            show::who(&names, member)
        ))?;
        self.remove_now(&mut replica, &remote, member).await?;
        println!(
            "{} is out, and the key is a new one.",
            show::who(&names, member)
        );
        self.after_sync(&mut replica, Some(&person)).await
    }

    async fn remove_now(
        &self,
        replica: &mut Replica,
        remote: &Remote,
        member: MemberId,
    ) -> anyhow::Result<()> {
        // On disk before anything else, so that it is not lost offline.
        replica.remove(member, self.clock.now())?;
        let done = async {
            let mut session = Session::open(replica, remote, &self.clock).await?;
            session.catch_up().await?;
            session.close().await;
            anyhow::Ok(())
        };
        done.await.context(
            "the removal is not in the log yet. This machine shares nothing until it is, and \
             tries again whenever it connects",
        )
    }

    fn give_up(&self, thread: ThreadId) -> anyhow::Result<()> {
        let person = Person::here("giving up a removal")?;
        let mut replica = self.home.replica(thread)?;
        let Some(waiting) = replica.unlogged()? else {
            bail!("nothing is waiting to be removed or changed");
        };
        let list = show::unlogged(&replica.names()?, &waiting);
        person.confirm(&format!(
            "These are not in the log yet, and are given up together:\n{list}\nGive them up? \
             Whoever was to be removed goes on reading what this machine shares. The server may \
             still have an entry that was sent, so it can take effect later all the same."
        ))?;
        replica.give_up(&waiting)?;
        println!("Given up:\n{list}\nThis machine shares again.");
        Ok(())
    }

    async fn redact(&self, thread: ThreadId, seq: u64) -> anyhow::Result<()> {
        let person = Person::here("erasing an entry")?;
        let (mut replica, remote) = self.open(thread)?;
        let shown = replica.entries(seq.saturating_sub(1), 1)?;
        let Some(shown) = shown.first().filter(|shown| shown.seq == seq) else {
            bail!("this machine has no entry {seq}");
        };
        print!(
            "{}",
            show::entry(shown, &replica.names()?, self.clock.now())
        );
        person.confirm(
            "Erase this for everyone? Copies that someone made stay. If it was a secret, replace \
             it.",
        )?;
        let mut session = Session::open(&mut replica, &remote, &self.clock).await?;
        session.redact(seq, self.clock.now()).await?;
        session.close().await;
        println!(
            "Erased here, and on the server if it is honest. Each machine erases its copy when the \
             server shows it the request, which a dishonest one can hold back until the thread ends."
        );
        Ok(())
    }

    fn drop_stopped(&self, thread: ThreadId, item: i64) -> anyhow::Result<()> {
        let person = Person::here("dropping stopped entries")?;
        let mut replica = self.home.replica(thread)?;
        let items = replica.entries_to_drop(item)?;
        person.confirm(&format!(
            "Drop local entry {item} and its already sealed followers from this source \
             ({} entries total)? They will never be retried. Copies already sent can still \
             appear in the log. Unsealed entries can go out on the next sync.",
            items.len()
        ))?;
        replica.drop_stopped(&items)?;
        println!("Dropped {} local entries.", items.len());
        Ok(())
    }

    async fn close(&self, thread: ThreadId) -> anyhow::Result<()> {
        let person = Person::here("closing a thread")?;
        let (mut replica, remote) = self.open_owned(thread)?;
        let pending = replica.pending_text()?;
        person.confirm(&format!(
            "Close the thread? Nobody can write or join any more, for good. \
             {} local entries still await the log. Once closed, any of these still pending \
             will never be shared. Entries already sent may still reach the log.",
            pending.len()
        ))?;
        let mut session = Session::open(&mut replica, &remote, &self.clock).await?;
        session.close_thread(self.clock.now(), &pending).await?;
        session.close().await;
        println!("Closed. Every copy stays readable.");
        Ok(())
    }

    async fn delete(&self, thread: ThreadId, server: bool) -> anyhow::Result<()> {
        if server {
            let person = Person::here("deleting the server's copy")?;
            let (mut replica, remote) = self.open_owned(thread)?;
            person.confirm("Delete the thread from the server, for everyone?")?;
            let mut session = Session::open(&mut replica, &remote, &self.clock).await?;
            session.delete_thread().await?;
            session.close().await;
            println!("Deleted from the server. Every member's own copy stays.");
            return Ok(());
        }
        let person = Person::here("deleting this machine's copy")?;
        // A copy that cannot be read can be deleted all the same.
        let replica = self.home.replica(thread);
        let is_owner = replica
            .as_ref()
            .is_ok_and(|replica| replica.meta().is_ok_and(|meta| meta.me == MemberId::OWNER));
        let is_open = replica
            .as_ref()
            .is_ok_and(|replica| !replica.state().is_closed());
        drop(replica);
        if is_owner && is_open {
            println!(
                "You own this thread. Without this copy nobody can invite, remove or close, for \
                 good. `duet thread close {thread}` ends it first."
            );
        }
        person.confirm(
            "Delete this machine's copy and its keys? Coming back would take a new invite.",
        )?;
        self.home.delete(thread)?;
        println!("Deleted from this machine.");
        Ok(())
    }

    fn open(&self, thread: ThreadId) -> anyhow::Result<(Replica, Remote)> {
        let replica = self.home.replica(thread)?;
        let remote = Remote::new(replica.meta()?.server);
        Ok((replica, remote))
    }

    /// The same, for what only the owner may do: say so before asking.
    fn open_owned(&self, thread: ThreadId) -> anyhow::Result<(Replica, Remote)> {
        let (replica, remote) = self.open(thread)?;
        anyhow::ensure!(
            replica.meta()?.me == MemberId::OWNER,
            "only the thread's owner can do that"
        );
        Ok((replica, remote))
    }

    /// The copy, with the newest entries if the server can be reached.
    async fn up_to_date(&self, thread: ThreadId) -> anyhow::Result<Replica> {
        self.synced(thread, None).await
    }

    async fn synced(&self, thread: ThreadId, limit: Option<Duration>) -> anyhow::Result<Replica> {
        let (mut replica, remote) = self.open(thread)?;
        let synced = match limit {
            Some(limit) => {
                flows::bring_up_to_date_within(limit, &mut replica, &remote, &self.clock).await
            },
            None => flows::bring_up_to_date(&mut replica, &remote, &self.clock).await,
        };
        match synced {
            Ok(used) if used >= 80 => {
                say!("the thread is {used}% full. Space is reserved for securing it.");
            },
            Ok(_) => {},
            Err(error) => say!("this copy may not be up to date: {error:#}"),
        }
        if let Some(warning) = replica.warning()? {
            say!("{warning}");
        }
        if !replica.state().is_closed() && !replica.stopped_notices()?.is_empty() {
            say!("some local entries stopped retrying. See `duet thread status {thread}`");
        }
        Ok(replica)
    }

    /// Tell the owner who joined, and who is out for joining too late, with
    /// the offer of a new invite.
    async fn after_sync(
        &self,
        replica: &mut Replica,
        person: Option<&Person>,
    ) -> anyhow::Result<()> {
        let here = match person {
            Some(_) => None,
            None => Person::here("hearing who joined").ok(),
        };
        self.greet(replica, person.or(here.as_ref()))?;
        for member in replica.dropped()? {
            let names = replica.names()?;
            let told = show::dropped(&names, member);
            let name = names.get(&member).map(|name| flows::clean(name));
            let (Some(person), Some(name)) = (person, name) else {
                say!("{told} `duet thread invite {} NAME`", replica.thread());
                continue;
            };
            println!("{told}");
            if person.agrees(&format!("Invite {name} again?"))? {
                let remote = Remote::new(replica.meta()?.server);
                self.invite_now(replica, &remote, &name).await?;
            }
            replica.dropped_told(member)?;
        }
        Ok(())
    }

    /// Show the owner the fingerprint of whoever joined and the log hash of
    /// each removal, once. An agent or a script does not use that up: with
    /// nobody at the terminal it waits for a command that has someone.
    fn greet(&self, replica: &mut Replica, person: Option<&Person>) -> anyhow::Result<()> {
        if replica.meta()?.me != MemberId::OWNER {
            return Ok(());
        }
        let new = match person {
            Some(_) => replica.new_members()?,
            None => Vec::new(),
        };
        if !new.is_empty() {
            let names = replica.names()?;
            for (member, fingerprint) in flows::members(replica)? {
                if let (true, Some(fingerprint)) = (new.contains(&member), fingerprint) {
                    say!(
                        "{} joined. Compare the fingerprint with them over another channel: \
                         {fingerprint}",
                        show::who(&names, member)
                    );
                    replica.greeted(member)?;
                }
            }
        }
        if person.is_some() {
            for seq in replica.new_removals()? {
                say!("{}", show::removal(replica, seq)?);
                replica.removal_shown(seq)?;
            }
        }
        self.home.tidy_invites(replica)
    }

    async fn status(&self, thread: Option<ThreadId>, at: Option<u64>) -> anyhow::Result<()> {
        let Some(thread) = thread else {
            for thread in self.home.threads()? {
                match self.home.replica(thread) {
                    Ok(replica) => println!(
                        "{thread} \"{}\" {}",
                        flows::clean(&replica.label()?.unwrap_or_default()),
                        show::standing(&replica, self.clock.now())?
                    ),
                    Err(error) => println!("{thread} {error:#}"),
                }
            }
            return Ok(());
        };
        if let Some(seq) = at {
            let mut replica = self.home.replica(thread)?;
            if replica.state().seq() < seq {
                replica = self.up_to_date(thread).await?;
            }
            println!("{}", show::log_hash(&replica, seq)?);
            return Ok(());
        }
        let mut replica = self.up_to_date(thread).await?;
        self.after_sync(&mut replica, None).await?;
        print!("{}", show::status(&mut replica, self.clock.now())?);
        Ok(())
    }
}

/// The token for creating threads, never from the command line.
fn creation_token(file: Option<&Path>) -> anyhow::Result<SecretString> {
    let Some(file) = file else {
        return match std::env::var(TOKEN) {
            Ok(token) if !token.trim().is_empty() => Ok(token.trim().to_owned().into()),
            _ => bail!(
                "creating a thread needs a token from whoever runs the server: set {TOKEN}, or \
                 name its file with --token-file"
            ),
        };
    };
    let rights = std::fs::metadata(file)
        .with_context(|| format!("could not read {}", file.display()))?
        .permissions();
    if rights.mode() & 0o077 != 0 {
        bail!(
            "others can read {}: make it private with `chmod 600`",
            file.display()
        );
    }
    Ok(std::fs::read_to_string(file)?.trim().to_owned().into())
}

/// A name that everyone sees, in one short line.
fn short_name(secrets: &Secrets, name: &str) -> anyhow::Result<String> {
    let name = duet_protocol::guest::clean_name(&secrets.text(name));
    anyhow::ensure!(!name.is_empty(), "that name has nothing in it to show");
    Ok(name)
}
