//! A server that is not on this machine is reached over https, by requests
//! and by the WebSocket. Here a TLS proxy stands in front of one, as it does
//! in earnest.

use std::net::SocketAddr;

use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::net::{TcpListener, TcpStream};
use ureq::{
    config::Config,
    unversioned::{
        resolver::{ResolvedSocketAddrs, Resolver},
        transport::NextTimeout,
    },
};

use super::*;
use crate::thread::remote::RemoteError;

const NAME: &str = "threads.example";

/// Finds every server at one address.
#[derive(Debug)]
pub(in crate::thread) struct Fixed(pub(in crate::thread) SocketAddr);

impl Resolver for Fixed {
    fn resolve(
        &self,
        _: &ureq::http::Uri,
        _: &Config,
        _: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let mut found = self.empty();
        found.push(self.0);
        Ok(found)
    }
}

/// Take TLS connections for `name`, and pass on what is inside to `server`.
async fn proxy(name: &str, server: SocketAddr) -> (SocketAddr, CertificateDer<'static>) {
    let made = rcgen::generate_simple_self_signed([name.to_owned()]).unwrap();
    let certificate = made.cert.der().clone();
    let key = PrivateKeyDer::try_from(made.signing_key.serialize_der()).unwrap();
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![certificate.clone()], key)
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut inside) = acceptor.accept(stream).await else {
                    return;
                };
                let mut on = TcpStream::connect(server).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut inside, &mut on).await;
            });
        }
    });
    (address, certificate)
}

async fn behind_a_proxy() -> World {
    World::called(Some(NAME.parse().unwrap()), Limits::default()).await
}

#[tokio::test]
async fn a_thread_is_made_joined_and_followed_over_tls() {
    let world = behind_a_proxy().await;
    let (address, root) = proxy(NAME, world.address).await;
    let remote = Remote::detour(world.name.clone(), address, Some(&root)).unwrap();
    let clock = world.clock();
    let body = CreatedBody {
        label: "parser".into(),
        name: "Alice".into(),
    };
    let thread = crate::thread::replica::new_thread().unwrap();
    let (now, end) = (world.time(), world.time() + DAY);
    let home = world.home("alice").dir(thread);
    let mut alice = Replica::create(&home, &world.name, &body, end, now).unwrap();
    let created = alice.outgoing(now).unwrap().remove(0).entry;
    let receipt = remote.create(&world.token, created).await.unwrap();
    alice.receipts(&[receipt]).unwrap();
    let mut session = Session::open(&mut alice, &remote, &clock).await.unwrap();
    let (_, link) = session.invite("Bob", now).await.unwrap();
    session.close().await;

    let invite = Invite::new(thread, link.secret.clone());
    let token = hex::encode(invite.admission_token().unwrap().expose()).into();
    let log = remote.join_log(thread, &token).await.unwrap();
    let home = world.home("bob").dir(thread);
    let mut bob = Replica::join(&home, &link, &log, now).unwrap();
    note(&mut bob, "over tls", now).unwrap();
    // Bob hands in his keys, Alice changes the thread's for him, and then his
    // note can go.
    for _ in 0..2 {
        for replica in [&mut bob, &mut alice] {
            let mut session = Session::open(replica, &remote, &clock).await.unwrap();
            session.settle().await.unwrap();
            session.catch_up().await.unwrap();
            session.close().await;
        }
    }
    assert_eq!(notes(&alice), ["over tls"]);
}

/// Neither way of asking takes a certificate that nobody vouches for, or one
/// that is for another name.
#[tokio::test]
async fn a_server_that_cannot_prove_its_name_is_told_nothing() {
    let world = behind_a_proxy().await;
    let (address, _) = proxy(NAME, world.address).await;
    let unknown = Remote::detour(world.name.clone(), address, None).unwrap();
    let (address, root) = proxy("elsewhere.example", world.address).await;
    let another = Remote::detour(world.name.clone(), address, Some(&root)).unwrap();
    let (thread, key) = (ThreadId([1; 16]), Secret::new(&[1; 32]));
    let why = |error: RemoteError| format!("{error:?}").to_lowercase();
    for remote in [unknown, another] {
        let asked = remote.access(thread, MemberId(1), &key).await;
        let error = why(asked.err().unwrap());
        assert!(error.contains("certificate"), "{error}");
        let start = State::new(thread).head();
        let connected = remote.connect(thread, &world.token, 0, start).await;
        let error = why(connected.err().unwrap());
        assert!(error.contains("certificate"), "{error}");
    }
}

/// The same with nothing but the server's name, as a person has it.
#[tokio::test]
async fn a_name_alone_means_https() {
    let remote = Remote::new("127.0.0.1.invalid:1".parse().unwrap());
    let key = Secret::new(&[1; 32]);
    let asked = remote.access(ThreadId([1; 16]), MemberId(1), &key).await;
    let error = format!("{:?}", asked.err().unwrap());
    assert!(error.contains("could not reach"), "{error}");
    assert!(!error.contains("scheme"), "{error}");
}
