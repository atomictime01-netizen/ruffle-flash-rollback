//! `SimNavigator`: an in-memory, frame-drained navigator.
//!
//! Every fetch is answered synchronously from the host's file provider (no network, no
//! wall-clock-dependent completion). The futures Ruffle spawns go into a `LocalPool` that
//! `Sim::step` drains at a fixed point in every frame, so a load always completes on the
//! same frame on every machine (hazard #1 in docs/SNAPSHOT_RFC.md).

use std::borrow::Cow;
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use encoding_rs::Encoding;
use futures::executor::LocalSpawner;
use futures::task::LocalSpawnExt;
use ruffle_core::backend::navigator::{
    async_return, create_specific_fetch_error, ErrorResponse, NavigationMethod, NavigatorBackend,
    OwnedFuture, Request, SuccessResponse,
};
use ruffle_core::indexmap::IndexMap;
use ruffle_core::loader::Error;
use ruffle_core::socket::{ConnectionState, SocketAction, SocketHandle};
use url::{ParseError, Url};

use crate::host;

/// Shared, host-visible record of everything the movie asked the navigator for.
#[derive(Default)]
pub struct FetchLog {
    pub entries: Vec<String>,
    pub fetches: u64,
    pub misses: u64,
    pub bytes: u64,
}

pub struct SimNavigator {
    spawner: LocalSpawner,
    base: Url,
    log: Rc<RefCell<FetchLog>>,
}

impl SimNavigator {
    pub fn new(spawner: LocalSpawner, base: Url, log: Rc<RefCell<FetchLog>>) -> Self {
        Self { spawner, base, log }
    }

    /// Map a resolved URL onto a host file path relative to the base URL.
    fn host_path(&self, url: &Url) -> Option<String> {
        if url.scheme() != self.base.scheme() || url.host_str() != self.base.host_str() {
            return None;
        }
        let rel = url.path().strip_prefix(self.base.path())?;
        let rel = percent_decode(rel);
        if rel.is_empty() { None } else { Some(rel) }
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

struct MemResponse {
    url: String,
    data: Option<Vec<u8>>,
    len: u64,
}

impl SuccessResponse for MemResponse {
    fn url(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.url)
    }

    fn set_url(&mut self, url: String) {
        self.url = url;
    }

    fn body(self: Box<Self>) -> OwnedFuture<Vec<u8>, Error> {
        let data = self.data.unwrap_or_default();
        Box::pin(async move { Ok(data) })
    }

    fn text_encoding(&self) -> Option<&'static Encoding> {
        None
    }

    fn status(&self) -> u16 {
        // Local file loads report status 0, like Flash Player.
        0
    }

    fn redirected(&self) -> bool {
        false
    }

    fn next_chunk(&mut self) -> OwnedFuture<Option<Vec<u8>>, Error> {
        // One chunk with the whole file, then end-of-stream.
        let chunk = self.data.take();
        Box::pin(async move { Ok(chunk) })
    }

    fn expected_length(&self) -> Result<Option<u64>, Error> {
        Ok(Some(self.len))
    }
}

impl NavigatorBackend for SimNavigator {
    fn navigate_to_url(
        &self,
        url: &str,
        target: &str,
        _vars_method: Option<(NavigationMethod, IndexMap<String, String>)>,
    ) {
        self.log
            .borrow_mut()
            .entries
            .push(format!("navigate_to_url {url} target={target} (ignored)"));
    }

    fn fetch(&self, request: Request) -> OwnedFuture<Box<dyn SuccessResponse>, ErrorResponse> {
        let raw = request.url().to_string();
        let url = match self.resolve_url(&raw) {
            Ok(url) => url,
            Err(e) => {
                return async_return(Err(create_specific_fetch_error("Invalid URL", &raw, e)));
            }
        };
        let mut log = self.log.borrow_mut();
        log.fetches += 1;
        let data = self.host_path(&url).and_then(|p| host::read_file(&p));
        match data {
            Some(data) => {
                log.bytes += data.len() as u64;
                log.entries.push(format!("fetch {url} -> {} bytes", data.len()));
                let response: Box<dyn SuccessResponse> = Box::new(MemResponse {
                    url: url.to_string(),
                    len: data.len() as u64,
                    data: Some(data),
                });
                async_return(Ok(response))
            }
            None => {
                log.misses += 1;
                log.entries.push(format!("fetch {url} -> MISS"));
                async_return(Err(create_specific_fetch_error(
                    "SimNavigator has no file for",
                    url.as_str(),
                    "",
                )))
            }
        }
    }

    fn resolve_url(&self, url: &str) -> Result<Url, ParseError> {
        match self.base.join(url) {
            Ok(u) => Ok(u),
            Err(_) => Url::parse(url),
        }
    }

    fn spawn_future(&mut self, future: OwnedFuture<(), Error>) {
        let log = self.log.clone();
        let _ = self.spawner.spawn_local(async move {
            if let Err(e) = future.await {
                log.borrow_mut().entries.push(format!("async error: {e}"));
            }
        });
    }

    fn pre_process_url(&self, url: Url) -> Url {
        url
    }

    fn connect_socket(
        &mut self,
        host: String,
        port: u16,
        _timeout: Duration,
        handle: SocketHandle,
        _receiver: async_channel::Receiver<Vec<u8>>,
        sender: async_channel::Sender<SocketAction>,
    ) {
        self.log
            .borrow_mut()
            .entries
            .push(format!("connect_socket {host}:{port} -> refused"));
        let _ = sender.try_send(SocketAction::Connect(handle, ConnectionState::Failed));
    }
}
