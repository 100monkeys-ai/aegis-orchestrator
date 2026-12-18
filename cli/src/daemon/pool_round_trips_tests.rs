//! The core's pool over a slow link (AEGIS ADR-152: a member's core reaches
//! PlanetScale's PgBouncer over the WAN, about 33 ms away). A link that
//! holds every byte for [`ONE_WAY`] each way stands between the pool and the
//! test PgBouncer (or PostgreSQL), so the time a query takes counts the
//! round trips it makes.

use super::{core_pool_options, core_pool_options_checking_after};
use sqlx::postgres::PgConnectOptions;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// The link's delay each way; a round trip is twice it.
const ONE_WAY: Duration = Duration::from_millis(25);
const ROUND_TRIP: Duration = Duration::from_millis(50);

/// The test's PgBouncer, as production's cores reach theirs, else its
/// PostgreSQL; in CI one must be set.
fn database_url() -> Option<String> {
    for name in ["AEGIS_TEST_PGBOUNCER_URL", "AEGIS_TEST_POSTGRES_URL"] {
        if let Ok(url) = std::env::var(name) {
            if !url.is_empty() {
                return Some(url);
            }
        }
    }
    if std::env::var_os("CI").is_some() {
        panic!("AEGIS_TEST_PGBOUNCER_URL is not set; in CI these tests must reach PgBouncer");
    }
    eprintln!("skipped: neither AEGIS_TEST_PGBOUNCER_URL nor AEGIS_TEST_POSTGRES_URL is set");
    None
}

/// A TCP link to `upstream` that delivers every byte [`ONE_WAY`] after it
/// was sent, in order, in both directions, and can be cut.
struct SlowLink {
    addr: SocketAddr,
    pumps: Arc<Mutex<Vec<JoinHandle<()>>>>,
    accept: JoinHandle<()>,
}

impl SlowLink {
    async fn to(upstream: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let pumps: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::default();
        let held = pumps.clone();
        let accept = tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let Ok(server) = TcpStream::connect(upstream).await else {
                    continue;
                };
                let _ = client.set_nodelay(true);
                let _ = server.set_nodelay(true);
                let (client_read, client_write) = client.into_split();
                let (server_read, server_write) = server.into_split();
                let mut pumps = held.lock().unwrap();
                pumps.extend(delayed(client_read, server_write));
                pumps.extend(delayed(server_read, client_write));
            }
        });
        Self {
            addr,
            pumps,
            accept,
        }
    }

    /// Drops every connection through the link, as a server that closed
    /// them would; new connections still pass.
    fn cut(&self) {
        for pump in self.pumps.lock().unwrap().drain(..) {
            pump.abort();
        }
    }
}

impl Drop for SlowLink {
    fn drop(&mut self) {
        self.accept.abort();
        self.cut();
    }
}

/// One direction of the link: what is read is written [`ONE_WAY`] later.
fn delayed(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
) -> [JoinHandle<()>; 2] {
    let (send, mut receive) = tokio::sync::mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
    let read = tokio::spawn(async move {
        let mut buffer = vec![0u8; 64 * 1024];
        while let Ok(n) = from.read(&mut buffer).await {
            if n == 0 || send.send((Instant::now(), buffer[..n].to_vec())).is_err() {
                break;
            }
        }
    });
    let write = tokio::spawn(async move {
        while let Some((at, bytes)) = receive.recv().await {
            tokio::time::sleep_until((at + ONE_WAY).into()).await;
            if to.write_all(&bytes).await.is_err() {
                break;
            }
        }
    });
    [read, write]
}

/// The test database's options, reached through `link`.
fn through(url: &str, link: &SlowLink) -> PgConnectOptions {
    url.parse::<PgConnectOptions>()
        .expect("the test URL parses")
        .host(&link.addr.ip().to_string())
        .port(link.addr.port())
}

async fn upstream_of(url: &str) -> SocketAddr {
    let options: PgConnectOptions = url.parse().expect("the test URL parses");
    let target = format!("{}:{}", options.get_host(), options.get_port());
    let mut found = tokio::net::lookup_host(target)
        .await
        .expect("the test database's host resolves");
    found.next().expect("the test database has an address")
}

/// A query on a warm pool makes one round trip, not two: the pool does not
/// ping a connection it used a moment ago before every query. Five
/// queries in a row take less than one and a half round trips each.
///
/// The pool has several connections, as a core's has: sqlx also pings a
/// connection as it goes back to the pool, in the background, which a
/// query waits for only when no other connection is free.
#[tokio::test]
async fn a_query_on_a_warm_connection_makes_one_round_trip() {
    let Some(url) = database_url() else {
        return;
    };
    let link = SlowLink::to(upstream_of(&url).await).await;
    let pool = core_pool_options(4)
        .connect_with(through(&url, &link))
        .await
        .expect("connect through the slow link");
    // Warm: every connection open and the statement prepared on it.
    for _ in 0..3 {
        let warming: Vec<_> = (0..4)
            .map(|_| sqlx::query("SELECT 1").fetch_one(&pool))
            .collect();
        for answered in futures::future::join_all(warming).await {
            answered.unwrap();
        }
    }
    tokio::time::sleep(ROUND_TRIP * 2).await;

    let started = Instant::now();
    for _ in 0..5 {
        sqlx::query("SELECT 1").fetch_one(&pool).await.unwrap();
    }
    let took = started.elapsed();
    pool.close().await;
    eprintln!(
        "five warm queries: {took:?}, {:.2} round trips each",
        took.as_secs_f64() / ROUND_TRIP.as_secs_f64() / 5.0
    );
    assert!(
        took < ROUND_TRIP * 15 / 2,
        "five queries on a warm connection took {took:?}, \
         {:.1} round trips of {ROUND_TRIP:?} each; one each is the bound",
        took.as_secs_f64() / ROUND_TRIP.as_secs_f64() / 5.0
    );
}

/// A connection unused for longer than the pool's check interval is
/// checked before it is used, so one the server closed meanwhile is
/// replaced instead of failing the query.
#[tokio::test]
async fn a_connection_closed_while_it_sat_unused_is_replaced_not_used() {
    let Some(url) = database_url() else {
        return;
    };
    let link = SlowLink::to(upstream_of(&url).await).await;
    let pool = core_pool_options_checking_after(1, Duration::from_millis(100))
        .connect_with(through(&url, &link))
        .await
        .expect("connect through the slow link");
    sqlx::query("SELECT 1").fetch_one(&pool).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    link.cut();

    let answered = sqlx::query("SELECT 1").fetch_one(&pool).await;
    pool.close().await;
    assert!(
        answered.is_ok(),
        "a query on a connection the server closed while it was unused failed: {answered:?}"
    );
}

/// The pool retires a connection before PlanetScale's PgBouncer closes the
/// server side of an unused one (`server_idle_timeout`, 600 s) and before
/// it recycles a server connection (`server_lifetime`, 3600 s), well inside
/// PlanetScale's 24-hour bound on any one connection.
#[test]
fn the_pool_retires_connections_inside_the_bouncers_limits() {
    let options = core_pool_options(10);
    let idle = options.get_idle_timeout();
    assert!(
        idle.is_some_and(|idle| idle < Duration::from_secs(600)),
        "idle timeout {idle:?} is not under PgBouncer's server_idle_timeout of 600 s"
    );
    let lifetime = options.get_max_lifetime();
    assert!(
        lifetime.is_some_and(|lifetime| lifetime < Duration::from_secs(3600)),
        "max lifetime {lifetime:?} is not under PgBouncer's server_lifetime of 3600 s"
    );
}
