//! Background page loading.
//!
//! A [`PageLoader`] owns a [`Document`] on a worker thread and hands immutable
//! [`Page`] snapshots back to the calling thread. The caller never needs the
//! source or `Document` to be `Send`: open it inside the closure passed to
//! [`PageLoader::spawn`]. This lets a UI thread request and prefetch pages
//! without blocking on format parsing.

use std::collections::HashSet;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use ofdbox_folio_ir::{DocumentInfo, Page, SourceFormat};

use crate::error::Error;
use crate::reader::{CacheOptions, Document, OpenOptions};

enum Command {
    Load { request: u64, page: usize },
    Prefetch { request: u64, page: usize },
}

/// One result produced by a [`PageLoader`].
#[derive(Debug)]
pub enum PageLoaderEvent {
    /// A requested page is ready. Damaged pages are returned as placeholders
    /// with `error` set.
    Loaded {
        /// Request identifier returned by [`PageLoader::request`].
        request: u64,
        /// Loaded page or placeholder.
        page: Arc<Page>,
        /// Page error when `page` is a placeholder.
        error: Option<String>,
    },
    /// A prefetch completed.
    Prefetched {
        /// Request identifier returned by [`PageLoader::prefetch`].
        request: u64,
        /// Page that was prefetched.
        page: usize,
    },
    /// A worker operation failed before producing a page.
    Failed {
        /// Request identifier.
        request: u64,
        /// Requested page.
        page: usize,
        /// Error message.
        message: String,
    },
}

impl PageLoaderEvent {
    /// The request identifier this event belongs to.
    pub fn request(&self) -> u64 {
        match self {
            Self::Loaded { request, .. }
            | Self::Prefetched { request, .. }
            | Self::Failed { request, .. } => *request,
        }
    }
}

/// Options for the convenience [`PageLoader`] constructors.
#[derive(Clone, Debug, Default)]
pub struct PageLoaderOptions {
    /// Explicit source format; auto-detected when `None`.
    pub format: Option<SourceFormat>,
    /// Reader page cache budget.
    pub cache: CacheOptions,
    /// Password for an encrypted document.
    pub password: Option<String>,
}

impl PageLoaderOptions {
    fn into_open_options(self) -> OpenOptions {
        OpenOptions {
            format: self.format,
            cache: self.cache,
            font_provider: None,
            password: self.password,
        }
    }
}

/// A background worker that loads pages from one [`Document`].
///
/// Build it with a closure that owns the document source; the closure and its
/// captured values must be `Send`, but the opened [`Document`] stays on the
/// worker thread.
pub struct PageLoader {
    commands: Sender<Command>,
    events: Receiver<PageLoaderEvent>,
    cancelled: HashSet<u64>,
    shared_cancelled: Arc<Mutex<HashSet<u64>>>,
    next: u64,
    info: DocumentInfo,
    worker: Option<JoinHandle<()>>,
}

impl PageLoader {
    /// Starts the worker and opens a document inside it.
    pub fn spawn<F>(open: F) -> Result<Self, Error>
    where
        F: FnOnce() -> Result<Document, Error> + Send + 'static,
    {
        let (command_tx, command_rx) = mpsc::channel::<Command>();
        let (event_tx, event_rx) = mpsc::channel::<PageLoaderEvent>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<DocumentInfo, String>>();
        let shared_cancelled = Arc::new(Mutex::new(HashSet::new()));
        let worker_cancelled = Arc::clone(&shared_cancelled);
        let worker = thread::Builder::new()
            .name("ofdbox-folio-loader".to_owned())
            .spawn(move || {
                let mut document = match open() {
                    Ok(document) => {
                        let info = document.info().clone();
                        let _ = ready_tx.send(Ok(info));
                        document
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(error.to_string()));
                        return;
                    }
                };
                while let Ok(command) = command_rx.recv() {
                    let (request, page, prefetch) = match command {
                        Command::Load { request, page } => (request, page, false),
                        Command::Prefetch { request, page } => (request, page, true),
                    };
                    if worker_cancelled
                        .lock()
                        .map(|set| set.contains(&request))
                        .unwrap_or(false)
                    {
                        if let Ok(mut set) = worker_cancelled.lock() {
                            set.remove(&request);
                        }
                        continue;
                    }
                    if prefetch {
                        let event = match document.prefetch(page) {
                            Ok(()) => PageLoaderEvent::Prefetched { request, page },
                            Err(error) => PageLoaderEvent::Failed {
                                request,
                                page,
                                message: error.to_string(),
                            },
                        };
                        if event_tx.send(event).is_err() {
                            break;
                        }
                    } else {
                        let event = match document.page_or_placeholder(page) {
                            Ok(load) => PageLoaderEvent::Loaded {
                                request,
                                page: load.page,
                                error: load.error.map(|error| error.to_string()),
                            },
                            Err(error) => PageLoaderEvent::Failed {
                                request,
                                page,
                                message: error.to_string(),
                            },
                        };
                        if event_tx.send(event).is_err() {
                            break;
                        }
                    }
                }
            })
            .map_err(|error| Error::Page(ofdbox_folio_ir::PageError::Io(error.to_string())))?;
        match ready_rx.recv() {
            Ok(Ok(info)) => Ok(Self {
                commands: command_tx,
                events: event_rx,
                cancelled: HashSet::new(),
                shared_cancelled,
                next: 1,
                info,
                worker: Some(worker),
            }),
            Ok(Err(message)) => {
                let _ = worker.join();
                Err(Error::Page(ofdbox_folio_ir::PageError::Decode(message)))
            }
            Err(_) => {
                let _ = worker.join();
                Err(Error::Page(ofdbox_folio_ir::PageError::Io(
                    "page loader stopped during open".to_owned(),
                )))
            }
        }
    }

    /// Opens a document from a path inside the worker using default options.
    pub fn open_path(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::open_path_with(path, PageLoaderOptions::default())
    }

    /// Opens a document from a path inside the worker.
    pub fn open_path_with(
        path: impl AsRef<Path>,
        options: PageLoaderOptions,
    ) -> Result<Self, Error> {
        let path = path.as_ref().to_path_buf();
        Self::spawn(move || Document::open_path(path, options.into_open_options()))
    }

    /// Opens a document from bytes inside the worker.
    pub fn open_bytes(bytes: Vec<u8>, options: PageLoaderOptions) -> Result<Self, Error> {
        Self::spawn(move || Document::open_bytes(bytes, options.into_open_options()))
    }

    /// Document information captured when the worker opened the document.
    pub fn info(&self) -> &DocumentInfo {
        &self.info
    }

    /// Number of pages in the opened document.
    pub fn page_count(&self) -> usize {
        self.info.page_count
    }

    /// Queues a page load and returns its request identifier.
    pub fn request(&mut self, page: usize) -> u64 {
        let request = self.next;
        self.next += 1;
        let _ = self.commands.send(Command::Load { request, page });
        request
    }

    /// Queues a page prefetch and returns its request identifier.
    pub fn prefetch(&mut self, page: usize) -> u64 {
        let request = self.next;
        self.next += 1;
        let _ = self.commands.send(Command::Prefetch { request, page });
        request
    }

    /// Queues prefetches for pages around `page` within `radius`.
    ///
    /// Returns the request identifiers in ascending page order.
    pub fn prefetch_around(&mut self, page: usize, radius: usize) -> Vec<u64> {
        let count = self.info().page_count;
        if count == 0 {
            return Vec::new();
        }
        let start = page.saturating_sub(radius).min(count - 1);
        let end = page.saturating_add(radius).min(count - 1);
        (start..=end).map(|page| self.prefetch(page)).collect()
    }

    /// Cancels a queued load or prefetch. The worker skips it if it has not
    /// started, and any event it already produced is discarded by
    /// [`Self::try_recv`].
    pub fn cancel(&mut self, request: u64) {
        self.cancelled.insert(request);
        if let Ok(mut set) = self.shared_cancelled.lock() {
            set.insert(request);
        }
    }

    /// Pops the next ready event without blocking.
    pub fn try_recv(&mut self) -> Option<PageLoaderEvent> {
        while let Ok(event) = self.events.try_recv() {
            if self.cancelled.remove(&event.request()) {
                continue;
            }
            return Some(event);
        }
        None
    }
}

impl Drop for PageLoader {
    fn drop(&mut self) {
        let (commands, _) = mpsc::channel();
        let _ = std::mem::replace(&mut self.commands, commands);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use ofdbox_folio_ir::{
        FixedDocument, Group, Page, PageInfo, Rect, Rotation, Scene, Size, SourceFormat,
    };

    use super::*;
    use crate::reader::ReaderOptions;

    fn fixed(pages: usize) -> FixedDocument {
        let mut document = FixedDocument::default();
        for _ in 0..pages {
            document.pages.push(Page::new(
                PageInfo {
                    media_box: Rect::new(0.0, 0.0, 100.0, 100.0),
                    crop_box: Rect::new(0.0, 0.0, 100.0, 100.0),
                    rotation: Rotation::None,
                    label: None,
                },
                Scene {
                    size: Size::new(100.0, 100.0),
                    root: Group::default(),
                    diagnostics: Vec::new(),
                },
            ));
        }
        document
    }

    fn wait(loader: &mut PageLoader, request: u64) -> PageLoaderEvent {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(event) = loader.try_recv()
                && event.request() == request
            {
                return event;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for page loader request {request}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn loads_and_prefetches_pages_on_a_worker() {
        let document = fixed(2);
        let mut loader = PageLoader::spawn(move || {
            Ok(Document::from_fixed(
                document,
                SourceFormat::Pdf,
                ReaderOptions::default(),
            ))
        })
        .expect("spawn");
        assert_eq!(loader.info().page_count, 2);

        let prefetch = loader.prefetch(0);
        assert!(matches!(
            wait(&mut loader, prefetch),
            PageLoaderEvent::Prefetched { page: 0, .. }
        ));

        let request = loader.request(1);
        match wait(&mut loader, request) {
            PageLoaderEvent::Loaded { page, error, .. } => {
                assert!(error.is_none());
                assert_eq!(page.info.media_box, Rect::new(0.0, 0.0, 100.0, 100.0));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn convenience_open_and_prefetch_around() {
        assert!(
            PageLoader::open_bytes(Vec::new(), PageLoaderOptions::default()).is_err(),
            "empty bytes must fail during worker open"
        );

        let document = fixed(3);
        let mut loader = PageLoader::spawn(move || {
            Ok(Document::from_fixed(
                document,
                SourceFormat::Pdf,
                ReaderOptions::default(),
            ))
        })
        .expect("spawn");
        assert_eq!(loader.page_count(), 3);
        let requests = loader.prefetch_around(1, 1);
        assert_eq!(requests.len(), 3);
        let mut seen = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while seen.len() < requests.len() {
            if let Some(event) = loader.try_recv() {
                assert!(matches!(event, PageLoaderEvent::Prefetched { .. }));
                seen.push(event.request());
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for prefetch-around events"
            );
            thread::sleep(Duration::from_millis(5));
        }
        for request in requests {
            assert!(seen.contains(&request));
        }
    }

    #[test]
    fn cancelled_requests_do_not_deliver_events() {
        let document = fixed(1);
        let mut loader = PageLoader::spawn(move || {
            Ok(Document::from_fixed(
                document,
                SourceFormat::Pdf,
                ReaderOptions::default(),
            ))
        })
        .expect("spawn");
        let request = loader.request(0);
        loader.cancel(request);
        let deadline = Instant::now() + Duration::from_millis(100);
        while Instant::now() < deadline {
            if let Some(event) = loader.try_recv() {
                assert_ne!(event.request(), request, "cancelled event was delivered");
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}
