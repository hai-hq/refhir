//! `GET` and `POST /admin/tenants/{name}/archive`: a tenant as one file, and a tenant from one.
//!
//! Both bodies go through this process a piece at a time, each on a thread of its own, since what
//! reads and writes them blocks. Neither has a limit on its size or on the time it takes as a whole.
//! What ends one is the other side standing still for [`STALLED`].

use std::io::{self, Read, Write};

use axum::body::Body;
use http_body_util::BodyExt as _;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};

use super::*;

pub const CONTENT_TYPE: &str = "application/vnd.refhir.tenant-archive";

/// How long the other side may send nothing, or take nothing, before it is given up. A tenant that is
/// read is kept from being removed, and the name of one that is loaded is taken, so neither may wait
/// for a client that is gone.
const STALLED: Duration = Duration::from_secs(600);
/// How long a replica waits for the primary to say something: indexes are built between the last
/// byte of an archive and the answer.
const PRIMARY_ANSWERS_WITHIN: Duration = Duration::from_secs(24 * 3_600);
/// How much is put together before it is sent, and how many of those wait to be taken.
const PIECE: usize = 64 * 1024;
const PIECES_WAITING: usize = 8;

/// Writes an archive, of a tenant that was found and is held for it.
pub type WriteArchive = Box<dyn FnOnce(&mut (dyn Write + Send)) -> io::Result<()> + Send>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LoadQuery {
    read_only: Option<bool>,
}

pub(super) async fn write(
    State(host): State<Arc<TenantHost>>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Some(refusal) = refuse_unauthenticated(&host, &headers) {
        return refusal;
    }
    match primary(&host, Method::GET, &path(&name), &headers, STALLED) {
        Here::Yes => {}
        Here::No(refusal) => return refusal,
        Here::Sent(request) => return fetched(request).await,
    }
    let admin = match admin(&host) {
        Ok(admin) => admin,
        Err(response) => return response,
    };
    let write = match blocking({
        let name = name.clone();
        move || admin.archive(&name)
    })
    .await
    {
        Ok(write) => write,
        Err(err) => return error(&err),
    };
    streamed(move |out| {
        write(out).inspect_err(|err| {
            tracing::error!("the archive of tenant `{name}` was not finished: {err}");
        })
    })
}

pub(super) async fn load(
    State(host): State<Arc<TenantHost>>,
    Path(name): Path<String>,
    query: Result<Query<LoadQuery>, axum::extract::rejection::QueryRejection>,
    request: axum::extract::Request,
) -> Response {
    // Whoever may not ask is answered at once, whatever they are still sending.
    if let Some(refusal) = refuse_unauthenticated(&host, request.headers()) {
        return refusal;
    }
    let waits = request
        .headers()
        .get(header::EXPECT)
        .is_some_and(|expect| expect.as_bytes().eq_ignore_ascii_case(b"100-continue"));
    let (parts, body) = request.into_parts();
    let mut body = ReadBody::new(body, waits);
    let read_only = match query {
        Ok(Query(query)) => query.read_only,
        Err(err) => {
            let refusal = error(&AdminError::new(StatusCode::BAD_REQUEST, err.body_text()));
            return refused(body, refusal).await;
        }
    };
    let path = match read_only {
        Some(read_only) => format!("{}?read_only={read_only}", path(&name)),
        None => path(&name),
    };
    let here = primary(
        &host,
        Method::POST,
        &path,
        &parts.headers,
        PRIMARY_ANSWERS_WITHIN,
    );
    let sent = match here {
        Here::Yes => None,
        Here::No(refusal) => return refused(body, refusal).await,
        Here::Sent(request) => Some(request),
    };
    if let Some(request) = sent {
        return on_a_thread(move || {
            let sent = request.set("content-type", CONTENT_TYPE).send(&mut body);
            match sent {
                Ok(response) | Err(ureq::Error::Status(_, response)) => passed_on(response),
                Err(err) => unreachable_primary(&err),
            }
        })
        .await;
    }
    let admin = match admin(&host) {
        Ok(admin) => admin,
        Err(response) => return refused(body, response).await,
    };
    let address = peer();
    // Not ended by the client going away once all of the archive is here: it then finds the tenant
    // by asking for it.
    on_a_thread(move || {
        BLOCKING_PEER.set(address);
        match admin.load_archive(&name, read_only, &mut body) {
            Ok(tenant) => {
                let mut response = reply(StatusCode::CREATED, with_served(&host, tenant));
                if let Ok(location) = HeaderValue::from_str(&format!("/admin/tenants/{name}")) {
                    response.headers_mut().insert(header::LOCATION, location);
                }
                response
            }
            Err(err) => {
                // Many clients read no answer before they have sent everything.
                body.discard();
                error(&err)
            }
        }
    })
    .await
}

/// `refusal`, once the client has sent all of its request: many clients read no answer before then.
async fn refused(mut body: ReadBody, refusal: Response) -> Response {
    on_a_thread(move || {
        body.discard();
        refusal
    })
    .await
}

fn path(name: &str) -> String {
    format!("/admin/tenants/{name}/archive")
}

/// Who answers a request about a tenant's archive.
enum Here {
    Yes,
    /// Nobody: this refusal does.
    No(Response),
    /// The primary, asked with this request.
    Sent(ureq::Request),
}

/// As `not_here` says it, for a request or an answer too large to hold.
fn primary(
    host: &TenantHost,
    method: Method,
    path_and_query: &str,
    headers: &HeaderMap,
    answers_within: Duration,
) -> Here {
    match host.role().as_str() {
        "primary" => Here::Yes,
        "replica" => match to_primary(host, method, path_and_query, headers, |agent| {
            agent
                .timeout_connect(Duration::from_secs(10))
                .timeout_read(answers_within)
                .timeout_write(STALLED)
        }) {
            Ok(request) => Here::Sent(request),
            Err(refusal) => Here::No(refusal),
        },
        _ => Here::No(standby()),
    }
}

/// The primary's archive, as it comes.
async fn fetched(request: ureq::Request) -> Response {
    let (tell, told) = oneshot::channel();
    let asked = thread("refhir-archive", move || {
        let _ = tell.send(request.call());
    });
    if let Err(err) = asked {
        return error(&err);
    }
    match told.await {
        Ok(Ok(response)) => {
            let mut from = response.into_reader();
            streamed(move |out| {
                // The client does not tell a connection that was cut from the end of an answer,
                // and the file does.
                let mut out = Whole {
                    out,
                    unpacked: flate2::write::GzDecoder::new(io::sink()),
                };
                io::copy(&mut from, &mut out)?;
                out.unpacked.try_finish()
            })
        }
        Ok(Err(ureq::Error::Status(_, response))) => on_a_thread(move || passed_on(response)).await,
        Ok(Err(err)) => unreachable_primary(&err),
        Err(_) => error(&AdminError::internal("the archive task stopped")),
    }
}

/// An answer of the primary that is not an archive.
fn passed_on(response: ureq::Response) -> Response {
    let status = StatusCode::from_u16(response.status()).unwrap_or(StatusCode::BAD_GATEWAY);
    let location = response.header("location").map(HeaderValue::from_str);
    let text = response.into_string().unwrap_or_default();
    let mut response = (status, [(header::CONTENT_TYPE, "application/json")], text).into_response();
    if let Some(Ok(location)) = location {
        response.headers_mut().insert(header::LOCATION, location);
    }
    response
}

fn unreachable_primary(err: &ureq::Error) -> Response {
    error(&AdminError::new(
        StatusCode::BAD_GATEWAY,
        format!("could not reach the primary: {err}"),
    ))
}

fn thread(name: &str, work: impl FnOnce() + Send + 'static) -> Result<(), AdminError> {
    // Not the runtime's: an archive takes as long as it takes, and the process may stop meanwhile.
    std::thread::Builder::new()
        .name(name.into())
        .spawn(work)
        .map(|_| ())
        .map_err(|err| AdminError::internal(format!("no thread for the archive: {err}")))
}

async fn on_a_thread(work: impl FnOnce() -> Response + Send + 'static) -> Response {
    let (tell, told) = oneshot::channel();
    let started = thread("refhir-archive", move || {
        let _ = tell.send(work());
    });
    if let Err(err) = started {
        return error(&err);
    }
    told.await
        .unwrap_or_else(|_| error(&AdminError::internal("the archive task stopped")))
}

/// An answer whose body is what `write` writes. If that fails, or stops, the body ends in an error
/// and not as a whole one does.
fn streamed(
    write: impl FnOnce(&mut (dyn Write + Send)) -> io::Result<()> + Send + 'static,
) -> Response {
    let (to, from) = mpsc::channel::<Piece>(PIECES_WAITING);
    let runtime = Handle::current();
    let started = thread("refhir-archive", move || {
        let mut out = WriteBody {
            to,
            runtime,
            piece: Vec::with_capacity(PIECE),
        };
        if write(&mut out).and_then(|()| out.flush()).is_ok() {
            let _ = out.send(Piece::End);
        }
    });
    if let Err(err) = started {
        return error(&err);
    }
    let pieces = futures_util::stream::unfold(Some(from), |from| async move {
        let mut from = from?;
        match from.recv().await {
            Some(Piece::Bytes(bytes)) => Some((Ok(bytes), Some(from))),
            Some(Piece::End) => None,
            None => Some((Err(io::Error::other("the archive was not finished")), None)),
        }
    });
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, CONTENT_TYPE),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from_stream(pieces),
    )
        .into_response()
}

/// Passes a gzip file on, and knows whether all of it was there.
struct Whole<'a> {
    out: &'a mut (dyn Write + Send),
    unpacked: flate2::write::GzDecoder<io::Sink>,
}

impl Write for Whole<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.unpacked.write_all(bytes)?;
        self.out.write_all(bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

enum Piece {
    Bytes(Bytes),
    End,
}

/// Writes to the body of an answer, as fast as it is taken.
struct WriteBody {
    to: mpsc::Sender<Piece>,
    runtime: Handle,
    piece: Vec<u8>,
}

impl WriteBody {
    fn send(&self, piece: Piece) -> io::Result<()> {
        let sent = self
            .runtime
            .block_on(async { tokio::time::timeout(STALLED, self.to.send(piece)).await });
        match sent {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "whoever asked for it is gone",
            )),
            Err(_) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "whoever asked for it takes no more of it",
            )),
        }
    }
}

impl Write for WriteBody {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.piece.extend_from_slice(bytes);
        if self.piece.len() >= PIECE {
            self.flush()?;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.piece.is_empty() {
            return Ok(());
        }
        let piece = std::mem::replace(&mut self.piece, Vec::with_capacity(PIECE));
        self.send(Piece::Bytes(piece.into()))
    }
}

/// Reads the body of a request as it comes.
struct ReadBody {
    body: Body,
    runtime: Handle,
    piece: Bytes,
    ended: bool,
    /// The client sends nothing until it is asked to go on, which the first read does.
    waits: bool,
}

impl ReadBody {
    fn new(body: Body, waits: bool) -> Self {
        Self {
            body,
            runtime: Handle::current(),
            piece: Bytes::new(),
            ended: false,
            waits,
        }
    }

    /// Takes what is still to come, so that the client comes to read the answer.
    fn discard(&mut self) {
        if !self.waits {
            let _ = io::copy(self, &mut io::sink());
        }
    }
}

impl Read for ReadBody {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        self.waits = false;
        while self.piece.is_empty() && !self.ended {
            let body = &mut self.body;
            let frame = self
                .runtime
                .block_on(async { tokio::time::timeout(STALLED, body.frame()).await });
            match frame {
                Ok(Some(Ok(frame))) => self.piece = frame.into_data().unwrap_or_default(),
                Ok(None) => self.ended = true,
                Ok(Some(Err(err))) => {
                    self.ended = true;
                    return Err(io::Error::new(io::ErrorKind::ConnectionAborted, err));
                }
                Err(_) => {
                    self.ended = true;
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "nothing more of it came",
                    ));
                }
            }
        }
        let take = into.len().min(self.piece.len());
        into[..take].copy_from_slice(&self.piece.split_to(take));
        Ok(take)
    }
}
